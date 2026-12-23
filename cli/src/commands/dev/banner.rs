use std::time::Duration;

use reqwest::Client;

use crate::ui;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ServiceState {
    Starting,
    Migrating,
    Ready,
}

impl ServiceState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Migrating => "migrating",
            Self::Ready => "ready",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Self::Starting => ui::icon::STARTING,
            Self::Migrating => ui::icon::MIGRATING,
            Self::Ready => ui::icon::READY,
        }
    }

    fn style(self) -> anstyle::Style {
        match self {
            Self::Starting | Self::Migrating => ui::YELLOW,
            Self::Ready => ui::GREEN,
        }
    }
}

#[derive(Clone, Debug)]
pub struct DevUrls {
    pub api: Option<String>,
    pub app: Option<String>,
    pub www: Option<String>,
    /// Extra `[[package.dev]]` services: (name, url), declaration order.
    pub extra: Vec<(String, String)>,
}

impl DevUrls {
    #[cfg(test)]
    pub fn defaults(start_api: bool, start_app: bool, start_www: bool) -> Self {
        Self {
            api: start_api.then(|| "http://localhost:3000".to_string()),
            app: start_app.then(|| "http://localhost:4200".to_string()),
            www: start_www.then(|| "http://localhost:4321".to_string()),
            extra: Vec::new(),
        }
    }

    fn extra_names(&self) -> impl Iterator<Item = &str> {
        self.extra.iter().map(|(name, _)| name.as_str())
    }

    pub fn api_readiness(&self) -> Option<String> {
        self.api
            .as_deref()
            .map(|u| format!("{}/readiness", u.trim_end_matches('/')))
    }

    pub fn api_liveness(&self) -> Option<String> {
        self.api
            .as_deref()
            .map(|u| format!("{}/liveness", u.trim_end_matches('/')))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BannerSnapshot {
    pub api: Option<ServiceState>,
    pub app: Option<ServiceState>,
    pub www: Option<ServiceState>,
    pub extra: Vec<ServiceState>,
}

struct BannerRow {
    name: String,
    url: String,
    state: ServiceState,
}

fn banner_rows(urls: &DevUrls, snap: &BannerSnapshot) -> Vec<BannerRow> {
    let mut rows = Vec::new();
    let mut push = |name: &str, url: &str, state| {
        rows.push(BannerRow {
            name: name.to_string(),
            url: url.to_string(),
            state,
        })
    };
    if let (Some(url), Some(state)) = (urls.www.as_deref(), snap.www) {
        push("www", url, state);
    }
    if let (Some(url), Some(state)) = (urls.app.as_deref(), snap.app) {
        push("app", url, state);
    }
    if let (Some(url), Some(state)) = (urls.api.as_deref(), snap.api) {
        push("api", url, state);
    }
    for ((name, url), state) in urls.extra.iter().zip(&snap.extra) {
        push(name, url, *state);
    }
    rows
}

/// Started services in banner order: `(name, url)`.
pub fn listed_services(urls: &DevUrls) -> Vec<(String, String)> {
    banner_rows(urls, &starting_snapshot(urls))
        .into_iter()
        .map(|r| (r.name, r.url))
        .collect()
}

pub fn render_banner(urls: &DevUrls, snap: &BannerSnapshot) -> String {
    render_banner_when(ui::Face::current(), urls, snap)
}

pub fn render_banner_when(face: ui::Face, urls: &DevUrls, snap: &BannerSnapshot) -> String {
    let rows = banner_rows(urls, snap);

    let name_w = ui::column_width(rows.iter().map(|r| r.name.as_str()));
    let url_w = ui::column_width(rows.iter().map(|r| r.url.as_str()));

    let row = |r: &BannerRow| {
        let lead = if face.emoji {
            format!("{} ", ui::label_icon(&r.name))
        } else {
            String::new()
        };
        let name = ui::paint_when(
            face.color,
            ui::label_style(&r.name),
            &format!("{:<name_w$}", r.name),
        );
        let state = ui::paint_when(face.color, r.state.style(), r.state.label());
        let state = if face.emoji {
            format!("{} {state}", r.state.icon())
        } else {
            state
        };
        format!("  {lead}{name}  {:<url_w$}  {state}\n", r.url)
            .trim_end()
            .to_string()
            + "\n"
    };

    let mut out = String::from("\n");
    let lead = if face.emoji {
        format!("{} ", ui::icon::DEV)
    } else {
        String::new()
    };
    out.push_str(&format!(
        "  {lead}{}\n",
        ui::paint_when(face.color, ui::DIM, "erno — Ctrl+C to stop")
    ));
    for r in &rows {
        out.push_str(&row(r));
    }
    out.push('\n');
    out
}

pub fn print_banner(urls: &DevUrls, snap: &BannerSnapshot) {
    ui::emit_block(ui::Stream::Err, &render_banner(urls, snap));
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transition {
    name: String,
    state: ServiceState,
}

const SERVICES: [&str; 3] = ["www", "app", "api"];

fn transitions(urls: &DevUrls, prev: &BannerSnapshot, next: &BannerSnapshot) -> Vec<Transition> {
    let pairs = [
        (prev.www, next.www),
        (prev.app, next.app),
        (prev.api, next.api),
    ];
    let mut out: Vec<Transition> = SERVICES
        .iter()
        .zip(pairs)
        .filter_map(|(name, (before, after))| match (before, after) {
            (Some(before), Some(after)) if before != after => Some(Transition {
                name: (*name).to_string(),
                state: after,
            }),
            _ => None,
        })
        .collect();
    for ((name, _), (before, after)) in urls
        .extra
        .iter()
        .zip(prev.extra.iter().zip(next.extra.iter()))
    {
        if before != after {
            out.push(Transition {
                name: name.clone(),
                state: *after,
            });
        }
    }
    out
}

pub fn render_transitions(face: ui::Face, changes: &[Transition], extra_names: &[&str]) -> String {
    let name_w = ui::column_width(SERVICES.iter().copied().chain(extra_names.iter().copied()));
    let mut out = String::new();
    for change in changes {
        let level = match change.state {
            ServiceState::Ready => ui::Level::Ok,
            ServiceState::Starting | ServiceState::Migrating => ui::Level::Info,
        };
        let lead = if face.emoji {
            format!("{} ", ui::label_icon(&change.name))
        } else {
            String::new()
        };
        let name = ui::paint_when(
            face.color,
            ui::label_style(&change.name),
            &format!("{:<name_w$}", change.name),
        );
        let state = ui::paint_when(face.color, change.state.style(), change.state.label());
        out.push_str(&ui::render_row(
            face,
            level,
            &format!("{lead}{name}  {state}"),
        ));
        out.push('\n');
    }
    out
}

fn print_transitions(changes: &[Transition], extra_names: &[&str]) {
    if ui::quiet() {
        return;
    }
    ui::emit_block(
        ui::Stream::Err,
        &render_transitions(ui::Face::current(), changes, extra_names),
    );
}

pub fn starting_snapshot(urls: &DevUrls) -> BannerSnapshot {
    BannerSnapshot {
        api: urls.api.as_ref().map(|_| ServiceState::Starting),
        app: urls.app.as_ref().map(|_| ServiceState::Starting),
        www: urls.www.as_ref().map(|_| ServiceState::Starting),
        extra: urls.extra.iter().map(|_| ServiceState::Starting).collect(),
    }
}

/// Probe HTTP endpoints and print a transition row whenever a service changes state.
pub fn spawn_readiness_watcher(urls: DevUrls) {
    tokio::spawn(async move {
        let client = match Client::builder()
            .timeout(Duration::from_millis(500))
            .redirect(reqwest::redirect::Policy::none())
            .build()
        {
            Ok(c) => c,
            Err(_) => return,
        };

        let mut last = starting_snapshot(&urls);
        loop {
            let next = probe_all(&client, &urls).await;
            if next != last {
                let names: Vec<&str> = urls.extra_names().collect();
                print_transitions(&transitions(&urls, &last, &next), &names);
                last = next;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });
}

pub fn state_named(snap: &BannerSnapshot, urls: &DevUrls, name: &str) -> Option<ServiceState> {
    match name {
        "www" => snap.www,
        "app" => snap.app,
        "api" => snap.api,
        other => urls
            .extra
            .iter()
            .zip(&snap.extra)
            .find(|((n, _), _)| n == other)
            .map(|(_, s)| *s),
    }
}

pub async fn probe_all(client: &Client, urls: &DevUrls) -> BannerSnapshot {
    let (api, app, www, extra) = tokio::join!(
        async {
            match urls.api.as_deref() {
                Some(_) => {
                    Some(probe_erno(client, urls.api_readiness(), urls.api_liveness()).await)
                }
                None => None,
            }
        },
        async {
            match urls.app.as_deref() {
                Some(url) => Some(probe_head(client, url).await),
                None => None,
            }
        },
        async {
            match urls.www.as_deref() {
                Some(url) => Some(probe_head(client, url).await),
                None => None,
            }
        },
        async {
            let mut extra = Vec::with_capacity(urls.extra.len());
            for (_, url) in &urls.extra {
                extra.push(probe_http(client, url).await);
            }
            extra
        },
    );
    BannerSnapshot {
        api,
        app,
        www,
        extra,
    }
}

async fn probe_erno(
    client: &Client,
    readiness: Option<String>,
    liveness: Option<String>,
) -> ServiceState {
    let Some(readiness) = readiness else {
        return ServiceState::Starting;
    };
    let (ready, live) = tokio::join!(is_up(client, &readiness), async {
        match &liveness {
            Some(url) => is_up(client, url).await,
            None => false,
        }
    });
    if ready {
        ServiceState::Ready
    } else if live {
        ServiceState::Migrating
    } else {
        ServiceState::Starting
    }
}

async fn probe_http(client: &Client, url: &str) -> ServiceState {
    probe_with(client, url, reqwest::Method::GET).await
}

async fn probe_head(client: &Client, url: &str) -> ServiceState {
    probe_with(client, url, reqwest::Method::HEAD).await
}

async fn probe_with(client: &Client, url: &str, method: reqwest::Method) -> ServiceState {
    match client.request(method, url).send().await {
        Ok(res) if res.status().as_u16() < 500 => ServiceState::Ready,
        _ => ServiceState::Starting,
    }
}

async fn is_up(client: &Client, url: &str) -> bool {
    match client.get(url).send().await {
        Ok(res) => res.status().as_u16() < 500,
        Err(_) => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FANCY: ui::Face = ui::Face {
        color: true,
        emoji: true,
    };

    fn snapshot(state: ServiceState, urls: &DevUrls) -> BannerSnapshot {
        BannerSnapshot {
            api: urls.api.as_ref().map(|_| state),
            app: urls.app.as_ref().map(|_| state),
            www: urls.www.as_ref().map(|_| state),
            extra: urls.extra.iter().map(|_| state).collect(),
        }
    }

    #[test]
    fn banner_includes_urls_and_states() {
        let urls = DevUrls::defaults(true, true, true);
        let snap = BannerSnapshot {
            api: Some(ServiceState::Ready),
            app: Some(ServiceState::Starting),
            www: Some(ServiceState::Ready),
            extra: vec![],
        };
        let text = render_banner_when(ui::Face::PLAIN, &urls, &snap);
        assert!(text.contains("http://localhost:3000"));
        assert!(text.contains("http://localhost:4200"));
        assert!(text.contains("http://localhost:4321"));
        assert!(text.contains("ready"));
        assert!(text.contains("starting"));
    }

    #[test]
    fn no_banner_row_ends_in_whitespace() {
        let urls = DevUrls::defaults(true, true, true);
        let snap = snapshot(ServiceState::Ready, &urls);
        for face in [ui::Face::PLAIN, FANCY] {
            for line in render_banner_when(face, &urls, &snap).lines() {
                assert_eq!(line, line.trim_end(), "trailing whitespace: {line:?}");
            }
        }
    }

    #[test]
    fn banner_shows_migrating() {
        let urls = DevUrls::defaults(true, true, false);
        let snap = BannerSnapshot {
            api: Some(ServiceState::Migrating),
            app: Some(ServiceState::Starting),
            www: None,
            extra: vec![],
        };
        let text = render_banner_when(ui::Face::PLAIN, &urls, &snap);
        assert!(text.contains("migrating"));
        assert!(!text.contains("www"));
    }

    #[test]
    fn banner_columns_line_up() {
        let mut urls = DevUrls::defaults(true, true, true);
        urls.www = Some("http://localhost:4321/a/much/longer/path".to_string());
        let snap = BannerSnapshot {
            api: Some(ServiceState::Ready),
            app: Some(ServiceState::Starting),
            www: Some(ServiceState::Ready),
            extra: vec![],
        };
        for face in [ui::Face::PLAIN, FANCY] {
            let text = render_banner_when(face, &urls, &snap);
            let offsets: Vec<usize> = text
                .lines()
                .filter_map(|l| {
                    ["ready", "starting", "migrating"]
                        .iter()
                        .find_map(|w| l.find(w))
                        .map(|byte| ui::display_width(&l[..byte]))
                })
                .collect();
            assert_eq!(offsets.len(), 3, "expected a state on every row:\n{text}");
            assert!(
                offsets.windows(2).all(|w| w[0] == w[1]),
                "state column ragged: {offsets:?}\n{text}"
            );
        }
    }

    #[test]
    fn only_changed_services_produce_a_row() {
        let urls = DevUrls::defaults(true, true, true);
        let before = starting_snapshot(&urls);
        let after = BannerSnapshot {
            api: Some(ServiceState::Ready),
            ..before.clone()
        };
        let changes = transitions(&urls, &before, &after);
        assert_eq!(
            changes,
            vec![Transition {
                name: "api".into(),
                state: ServiceState::Ready,
            }]
        );
        let text = render_transitions(ui::Face::PLAIN, &changes, &[]);
        assert_eq!(text, "  ok    api  ready\n");
    }

    #[test]
    fn extra_service_row_follows_api() {
        let mut urls = DevUrls::defaults(true, false, false);
        urls.extra.push((
            "vision".into(),
            "http://localhost:8765/tools/solve_studio/".into(),
        ));
        let text = render_banner_when(ui::Face::PLAIN, &urls, &starting_snapshot(&urls));
        let api = text.find("api").expect("api row");
        let vision = text.find("vision").expect("vision row");
        assert!(vision > api, "{text}");
        assert!(text.contains("http://localhost:8765/tools/solve_studio/"));
    }

    #[test]
    fn extra_transition_uses_the_package_name() {
        let mut urls = DevUrls::defaults(true, false, false);
        urls.extra
            .push(("vision".into(), "http://localhost:8765/".into()));
        let before = starting_snapshot(&urls);
        let mut after = before.clone();
        after.extra = vec![ServiceState::Ready];
        let changes = transitions(&urls, &before, &after);
        assert_eq!(
            changes,
            vec![Transition {
                name: "vision".into(),
                state: ServiceState::Ready,
            }]
        );
        let names = ["vision"];
        let text = render_transitions(ui::Face::PLAIN, &changes, &names);
        assert!(text.contains("vision"));
        assert!(text.contains("ready"));
    }
}
