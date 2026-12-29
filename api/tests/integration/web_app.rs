use std::borrow::Cow;
use std::collections::HashMap;

use axum::Router;
use erno::app::App;
use erno::database::migrations::Migrator;
use erno::web_app::WebAssets;
use erno_test_utils::{no_fixtures, setup_test, test_boot, TestUtils};
use serde_json::json;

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
