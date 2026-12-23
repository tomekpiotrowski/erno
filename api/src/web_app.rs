//! Docs: docs/src/content/docs/api/web-app.md
use std::borrow::Cow;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::http::header::{ALLOW, CACHE_CONTROL, CONTENT_TYPE};
use axum::http::{Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use mime_guess::from_path;

const INDEX: &str = "index.html";

/// Paths that belong to the server itself. A miss under one of them is a
/// plain 404, never the application's page.
const SERVER_PREFIXES: [&str; 3] = ["api", "ws", "dev"];

/// The files of the browser application that the server hands out itself.
///
/// Serving the browser application from the same origin as the API removes
/// the second web server and the cross-origin set-up, and lets a deployment
/// be one binary. Implement this for wherever the built files live: compiled
/// into the binary, or a directory ([`DirectoryAssets`]).
pub trait WebAssets: Send + Sync + 'static {
    /// The contents of the file at `path`, or `None` when there is no such file.
    ///
    /// `path` is relative, uses `/` separators, has no leading slash and is
    /// already percent-decoded (for example `assets/logo.svg`).
    fn get(&self, path: &str) -> Option<Cow<'static, [u8]>>;
}

/// Serves the files of a directory, read from disk on every request.
///
/// Meant for development and for deployments that ship the built application
/// next to the binary. Requests that would leave the directory are refused.
pub struct DirectoryAssets {
    root: PathBuf,
}

impl DirectoryAssets {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }
}

impl WebAssets for DirectoryAssets {
    fn get(&self, path: &str) -> Option<Cow<'static, [u8]>> {
        let relative = Path::new(path);
        let stays_inside = relative
            .components()
            .all(|component| matches!(component, Component::Normal(_)));
        if !stays_inside {
            return None;
        }
        let canonical_root = fs::canonicalize(&self.root).ok()?;
        let candidate = fs::canonicalize(self.root.join(relative)).ok()?;
        if !candidate.starts_with(&canonical_root) {
            return None;
        }
        fs::read(candidate).ok().map(Cow::Owned)
    }
}

/// Answer a request that matched no route with a file of the browser application.
///
/// - `GET /` and any path that names no file and has no extension get
///   `index.html`, so links into the application's own routes work.
/// - A path with an extension is a file request: the file or 404.
/// - Paths under the server's own prefixes (`/api`, `/ws`, …) are always 404.
/// - Only `GET` and `HEAD` are answered.
///
/// `index.html` is sent with `Cache-Control: no-cache` so a new build is
/// picked up on the next visit; other files carry no caching header.
pub(crate) async fn serve(assets: Arc<dyn WebAssets>, method: Method, uri: Uri) -> Response {
    let raw_path = uri.path().trim_start_matches('/');
    let Ok(path) = percent_decode(raw_path) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let path = path.trim_start_matches('/').to_string();

    if is_server_path(&path) {
        return StatusCode::NOT_FOUND.into_response();
    }
    if method != Method::GET && method != Method::HEAD {
        return (StatusCode::METHOD_NOT_ALLOWED, [(ALLOW, "GET, HEAD")]).into_response();
    }

    let lookup = tokio::task::spawn_blocking(move || {
        if !path.is_empty() && path != INDEX {
            if let Some(contents) = assets.get(&path) {
                return Some((path, contents, false));
            }
            if names_a_file(&path) {
                return None;
            }
        }
        assets
            .get(INDEX)
            .map(|contents| (INDEX.to_string(), contents, true))
    })
    .await
    .ok()
    .flatten();

    match lookup {
        Some((resolved_path, contents, revalidate)) => {
            file_response(&resolved_path, contents, revalidate)
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn is_server_path(path: &str) -> bool {
    SERVER_PREFIXES.iter().any(|prefix| {
        path.strip_prefix(prefix)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
    })
}

/// Whether the last segment has an extension, as file names do and
/// application routes do not.
fn names_a_file(path: &str) -> bool {
    path.rsplit('/')
        .next()
        .is_some_and(|segment| segment.contains('.'))
}

fn file_response(path: &str, contents: Cow<'static, [u8]>, revalidate: bool) -> Response {
    let content_type = from_path(path).first_or_octet_stream();
    let mut response = Response::builder().header(CONTENT_TYPE, content_type.as_ref());
    if revalidate {
        response = response.header(CACHE_CONTROL, "no-cache");
    }
    response
        .body(Body::from(contents.into_owned()))
        .expect("a file response is valid")
}

/// Decode `%XX` escapes; an invalid escape or a result that is not UTF-8 is an error.
fn percent_decode(path: &str) -> Result<String, ()> {
    let bytes = path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = bytes.get(index + 1..index + 3).ok_or(())?;
            let hex = std::str::from_utf8(hex).map_err(|_| ())?;
            decoded.push(u8::from_str_radix(hex, 16).map_err(|_| ())?);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(decoded).map_err(|_| ())
}

#[cfg(test)]
mod tests {
    use std::borrow::Cow;
    use std::collections::HashMap;
    use std::env::temp_dir;
    use std::fs::{create_dir_all, remove_dir_all, write};

    use axum::Router;
    use lets_expect::lets_expect;
    use serde_json::json;
    use uuid::Uuid;

    use super::{is_server_path, names_a_file, percent_decode, DirectoryAssets, WebAssets};
    use crate::app::App;
    use crate::database::migrations::Migrator;
    use crate::tests::{no_fixtures, setup_test, test_boot, TestUtils};

    struct Files(HashMap<&'static str, &'static str>);

    impl WebAssets for Files {
        fn get(&self, path: &str) -> Option<Cow<'static, [u8]>> {
            self.0
                .get(path)
                .map(|contents| Cow::Borrowed(contents.as_bytes()))
        }
    }

    fn application() -> Files {
        Files(HashMap::from([
            ("index.html", "<html>app</html>"),
            ("main.js", "console.log(1)"),
            ("assets/logo.svg", "<svg/>"),
            ("assets/my file.txt", "spaced"),
        ]))
    }

    fn empty_router(_app: App) -> Router {
        Router::new()
    }

    async fn serving(files: Files) -> TestUtils {
        let boot = test_boot(empty_router).with_web_app(files);
        setup_test::<Migrator, _>(boot, no_fixtures).await
    }

    async fn get(test: &TestUtils, path: &str) -> (u16, String, String) {
        let response = test.server.get(path).await;
        let content_type = response
            .headers()
            .get("content-type")
            .map(|value| value.to_str().unwrap().to_string())
            .unwrap_or_default();
        (
            response.status_code().as_u16(),
            content_type,
            response.text(),
        )
    }

    #[tokio::test]
    async fn the_root_serves_the_page_and_asks_browsers_to_revalidate_it() {
        let test = serving(application()).await;

        let response = test.server.get("/").await;

        assert_eq!(response.status_code(), 200);
        assert_eq!(response.headers()["content-type"], "text/html");
        assert_eq!(response.headers()["cache-control"], "no-cache");
        assert_eq!(response.text(), "<html>app</html>");
    }

    #[tokio::test]
    async fn the_page_is_also_served_under_its_own_name() {
        let test = serving(application()).await;

        let response = test.server.get("/index.html").await;

        assert_eq!(response.text(), "<html>app</html>");
        assert_eq!(response.headers()["cache-control"], "no-cache");
    }

    #[tokio::test]
    async fn files_are_served_with_their_content_type_and_no_caching_header() {
        let test = serving(application()).await;

        let response = test.server.get("/main.js").await;
        assert_eq!(response.status_code(), 200);
        assert_eq!(response.headers()["content-type"], "text/javascript");
        assert!(response.headers().get("cache-control").is_none());
        assert_eq!(response.text(), "console.log(1)");

        assert_eq!(
            get(&test, "/assets/logo.svg").await,
            (200, "image/svg+xml".to_string(), "<svg/>".to_string())
        );
    }

    #[tokio::test]
    async fn escaped_characters_in_a_path_are_decoded() {
        let test = serving(application()).await;

        let (status, _, body) = get(&test, "/assets/my%20file.txt").await;

        assert_eq!((status, body.as_str()), (200, "spaced"));
    }

    #[tokio::test]
    async fn a_broken_escape_is_a_bad_request() {
        let test = serving(application()).await;

        assert_eq!(get(&test, "/assets/%zz").await.0, 400);
    }

    #[tokio::test]
    async fn application_routes_get_the_page() {
        let test = serving(application()).await;

        for path in ["/rooms", "/rooms/kitchen", "/rooms/kitchen/"] {
            let (status, content_type, body) = get(&test, path).await;
            assert_eq!(
                (status, content_type.as_str(), body.as_str()),
                (200, "text/html", "<html>app</html>"),
                "{path}"
            );
        }
    }

    #[tokio::test]
    async fn a_missing_file_is_not_found_rather_than_the_page() {
        let test = serving(application()).await;

        assert_eq!(get(&test, "/missing.js").await.0, 404);
        assert_eq!(get(&test, "/assets/missing.png").await.0, 404);
    }

    #[tokio::test]
    async fn misses_under_the_servers_own_paths_are_not_found() {
        let test = serving(application()).await;

        for path in [
            "/api",
            "/api/nothing-here",
            "/ws/nothing-here",
            "/dev/nothing-here",
        ] {
            assert_eq!(get(&test, path).await.0, 404, "{path}");
        }
    }

    #[tokio::test]
    async fn a_path_that_only_starts_like_a_server_path_is_an_application_route() {
        let test = serving(application()).await;

        assert_eq!(get(&test, "/apiary").await.0, 200);
    }

    #[tokio::test]
    async fn the_servers_own_routes_are_unaffected() {
        let test = serving(application()).await;

        assert_eq!(get(&test, "/liveness").await.0, 200);
        let sign_in = test
            .server
            .post("/api/auth/login")
            .json(&json!({ "email": "nobody@example.com", "password": "password123" }))
            .await;
        assert_eq!(sign_in.status_code(), 401);
    }

    #[tokio::test]
    async fn only_reading_is_allowed() {
        let test = serving(application()).await;

        let response = test.server.post("/").await;

        assert_eq!(response.status_code(), 405);
        assert_eq!(response.headers()["allow"], "GET, HEAD");
    }

    #[tokio::test]
    async fn without_a_page_application_routes_are_not_found() {
        let test = serving(Files(HashMap::from([("main.js", "x")]))).await;

        assert_eq!(get(&test, "/").await.0, 404);
        assert_eq!(get(&test, "/rooms").await.0, 404);
        assert_eq!(get(&test, "/main.js").await.0, 200);
    }

    #[tokio::test]
    async fn without_a_web_application_nothing_is_served_at_the_root() {
        let test = setup_test::<Migrator, _>(test_boot(empty_router), no_fixtures).await;

        assert_eq!(get(&test, "/").await.0, 404);
        assert_eq!(get(&test, "/rooms").await.0, 404);
    }

    /// A directory holding `index.html` and `assets/logo.svg`, beside a file
    /// that must stay out of reach.
    struct Directory {
        parent: std::path::PathBuf,
        assets: DirectoryAssets,
    }

    impl Directory {
        fn new() -> Self {
            let parent = temp_dir().join(format!("erno-web-app-{}", Uuid::new_v4()));
            let root = parent.join("public");
            create_dir_all(root.join("assets")).unwrap();
            write(root.join("index.html"), "<html>disk</html>").unwrap();
            write(root.join("assets/logo.svg"), "<svg/>").unwrap();
            write(parent.join("secret.txt"), "secret").unwrap();
            Self {
                assets: DirectoryAssets::new(root),
                parent,
            }
        }

        fn read(&self, path: &str) -> Option<String> {
            self.assets
                .get(path)
                .map(|contents| String::from_utf8(contents.into_owned()).unwrap())
        }
    }

    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = remove_dir_all(&self.parent);
        }
    }

    lets_expect! {
        expect(directory.read(path)) {
            let directory = Directory::new();

            when(path = "index.html") as a_file_at_the_top { to equal(Some("<html>disk</html>".to_string())) }
            when(path = "assets/logo.svg") as a_file_in_a_folder { to equal(Some("<svg/>".to_string())) }
            when(path = "missing.txt") as a_missing_file { to be_none }
            when(path = "assets") as a_folder { to be_none }
            when(path = "../secret.txt") as a_path_leaving_the_directory { to be_none }
            when(path = "assets/../../secret.txt") as a_path_leaving_through_a_folder { to be_none }
            when(path = "/etc/hostname") as an_absolute_path { to be_none }
        }

        expect(is_server_path(path)) {
            when(path = "api") as the_prefix_itself { to be_true }
            when(path = "api/users") as below_the_prefix { to be_true }
            when(path = "apiary") as a_longer_word { to be_false }
            when(path = "rooms/api") as the_prefix_deeper_down { to be_false }
            when(path = "") as the_root { to be_false }
        }

        expect(names_a_file(path)) {
            when(path = "main.js") as a_file { to be_true }
            when(path = "assets/logo.svg") as a_file_in_a_folder { to be_true }
            when(path = "rooms") as a_route { to be_false }
            when(path = "v1.2/rooms") as a_route_below_a_dotted_folder { to be_false }
            when(path = "rooms/") as a_route_with_a_trailing_slash { to be_false }
        }

        expect(percent_decode(path)) {
            when(path = "plain/path") as nothing_escaped { to equal(Ok("plain/path".to_string())) }
            when(path = "my%20file") as an_escaped_space { to equal(Ok("my file".to_string())) }
            when(path = "%C5%BCaluzje") as escaped_letters_outside_ascii { to equal(Ok("żaluzje".to_string())) }
            when(path = "%zz") as letters_that_are_not_hex { to be_err }
            when(path = "end%2") as an_escape_cut_short { to be_err }
            when(path = "%FF") as bytes_that_are_not_text { to be_err }
        }
    }
}
