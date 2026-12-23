use std::time::Instant;

use super::super::banner::{listed_services, state_named, BannerSnapshot, DevUrls, ServiceState};
use super::super::log::{is_error_line, LogLine};
use super::devapi::{DevJob, MigrationStatus, MockEmail};

#[derive(Clone, Debug)]
pub struct ServiceRow {
    pub num: usize,
    pub name: String,
    pub url: String,
    pub state: ServiceState,
    pub cmd: String,
    pub watch: String,
    pub pid: Option<u32>,
}

#[derive(Debug)]
pub struct TuiState {
    pub project: String,
    pub boot: Instant,
    pub services: Vec<ServiceRow>,
    pub logs: Vec<LogLine>,
    /// `None` means every service (`0`). Otherwise an index into `services`.
    pub focus: Option<usize>,
    /// Newest log rows sitting below the pane. `0` is follow (pinned to the end).
    pub log_offset: usize,
    /// Inner height of the LOG pane, set from the terminal size each tick.
    /// Caps `log_offset` so ↑ cannot hide lines that still fit.
    pub log_view_height: usize,
    pub paused: bool,
    pub failures_only: bool,
    pub quit: bool,
    pub toast: String,
    pub lens: LensMode,
    pub emails: Vec<MockEmail>,
    pub jobs: Vec<DevJob>,
    pub migrations: MigrationStatus,
    /// Next draw should wipe the physical screen so a shorter log cannot leave
    /// cells from the previous service. Set on focus changes.
    pub force_redraw: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LensMode {
    Service,
    Mail,
    Jobs,
}

impl TuiState {
    pub fn new(project: impl Into<String>, urls: &DevUrls) -> Self {
        let services = listed_services(urls)
            .into_iter()
            .enumerate()
            .map(|(i, (name, url))| {
                let (cmd, watch) = service_meta(&name);
                ServiceRow {
                    num: i + 1,
                    name,
                    url,
                    state: ServiceState::Starting,
                    cmd: cmd.into(),
                    watch: watch.into(),
                    pid: None,
                }
            })
            .collect();
        Self {
            project: project.into(),
            boot: Instant::now(),
            services,
            logs: Vec::new(),
            focus: None,
            log_offset: 0,
            log_view_height: 0,
            paused: false,
            failures_only: false,
            quit: false,
            toast: String::new(),
            lens: LensMode::Service,
            emails: Vec::new(),
            jobs: Vec::new(),
            migrations: MigrationStatus::default(),
            force_redraw: false,
        }
    }

    pub fn apply_snapshot(&mut self, urls: &DevUrls, snap: &BannerSnapshot) {
        for svc in &mut self.services {
            if let Some(st) = state_named(snap, urls, &svc.name) {
                svc.state = st;
            }
        }
    }

    pub fn target_service(&self) -> Option<&ServiceRow> {
        self.focus
            .and_then(|i| self.services.get(i))
            .or(self.services.first())
    }

    pub fn say(&mut self, msg: impl Into<String>) {
        self.toast = msg.into();
    }

    pub fn ingest_logs(&mut self, lines: Vec<LogLine>) {
        if !self.paused {
            self.logs = lines;
        }
    }

    pub fn log_row_count(&self) -> usize {
        self.visible_logs().len()
    }

    pub fn max_log_offset(&self) -> usize {
        self.log_row_count().saturating_sub(self.log_view_height)
    }

    pub fn clamp_log_offset(&mut self) {
        let max = self.max_log_offset();
        if self.log_offset > max {
            self.log_offset = max;
        }
    }

    pub fn visible_logs(&self) -> Vec<&LogLine> {
        self.logs
            .iter()
            .filter(|line| {
                if let Some(i) = self.focus {
                    if self.services.get(i).is_none_or(|s| s.name != line.label) {
                        return false;
                    }
                }
                if self.failures_only && !is_error_line(&line.line) {
                    return false;
                }
                true
            })
            .collect()
    }

    /// Clipboard text for the LOG pane: the current service / failures filter,
    /// untruncated and with ANSI stripped, matching `.erno/dev.log`.
    pub fn visible_log_text(&self) -> String {
        let mut out = String::new();
        for line in self.visible_logs() {
            let body = crate::ui::strip_ansi(&line.line);
            out.push('[');
            out.push_str(&line.label);
            out.push_str("] ");
            out.push_str(&body);
            out.push('\n');
        }
        out
    }

    pub fn elapsed(&self) -> String {
        fmt_elapsed(self.boot.elapsed().as_secs())
    }
}

pub fn service_meta(name: &str) -> (&'static str, &'static str) {
    match name {
        "api" => ("cargo run", "api/"),
        "app" => ("bun run start", "app/"),
        "www" => ("bun run dev", "www/"),
        _ => ("", ""),
    }
}

/// Visible `[start, end)` of a follow-the-bottom log.
///
/// `offset` is how many newest rows sit below the window (`0` = follow).
/// The window never shrinks below `min(row_count, view_h)`: when the lines
/// fit, offset is ignored; when they overflow, the pane stays full.
pub fn log_window(row_count: usize, view_h: usize, offset: usize) -> (usize, usize) {
    let offset = offset.min(row_count.saturating_sub(view_h));
    let end = row_count.saturating_sub(offset);
    let start = end.saturating_sub(view_h);
    (start, end)
}

pub fn fmt_elapsed(secs: u64) -> String {
    let h = secs / 3600;
    let m = (secs % 3600) / 60;
    let s = secs % 60;
    if h > 0 {
        format!("{h}h{m:02}m")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_state_lists_started_services_in_banner_order() {
        let urls = DevUrls::defaults(true, true, true);
        let state = TuiState::new("teryon", &urls);
        let names: Vec<&str> = state.services.iter().map(|s| s.name.as_str()).collect();
        assert!(names.contains(&"api"));
        assert!(names.contains(&"app"));
        assert!(names.contains(&"www"));
        assert_eq!(state.services[0].num, 1);
        assert!(state.focus.is_none());
        assert_eq!(state.target_service().unwrap().name, names[0]);
        assert_eq!(service_meta("api"), ("cargo run", "api/"));
    }

    #[test]
    fn elapsed_formats_hours_then_minutes() {
        assert_eq!(fmt_elapsed(4), "4s");
        assert_eq!(fmt_elapsed(65), "1m05s");
        assert_eq!(fmt_elapsed(3852), "1h04m");
    }
    #[test]
    fn visible_log_text_matches_the_file_log_and_strips_ansi() {
        let urls = DevUrls::defaults(true, true, true);
        let mut state = TuiState::new("teryon", &urls);
        let app = state
            .services
            .iter()
            .position(|s| s.name == "app")
            .expect("app");
        state.focus = Some(app);
        state.logs = vec![
            LogLine::new("api", "api-only"),
            LogLine::new("app", "\u{1b}[31merror boom\u{1b}[0m"),
            LogLine::new("app", "still going"),
        ];
        assert_eq!(
            state.visible_log_text(),
            "[app] error boom\n[app] still going\n"
        );
        state.failures_only = true;
        assert_eq!(state.visible_log_text(), "[app] error boom\n");
        state.focus = None;
        state.logs.clear();
        assert!(state.visible_log_text().is_empty());
    }

    #[test]
    fn log_window_keeps_every_line_when_they_fit() {
        assert_eq!(log_window(5, 20, 0), (0, 5));
        assert_eq!(log_window(5, 20, 1), (0, 5));
        assert_eq!(log_window(5, 20, 99), (0, 5));
        assert_eq!(log_window(0, 20, 3), (0, 0));
    }

    #[test]
    fn log_window_scrolls_the_newest_out_only_when_the_pane_is_full() {
        assert_eq!(log_window(10, 4, 0), (6, 10));
        assert_eq!(log_window(10, 4, 1), (5, 9));
        assert_eq!(log_window(10, 4, 6), (0, 4));
        assert_eq!(log_window(10, 4, 99), (0, 4));
    }

    fn log(label: &str, line: &str) -> LogLine {
        LogLine::new(label, line)
    }

    #[test]
    fn max_log_offset_is_the_overflow_not_the_line_count() {
        let urls = DevUrls::defaults(true, true, true);
        let mut state = TuiState::new("teryon", &urls);
        state.log_view_height = 8;
        state.logs = (0..5).map(|i| log("api", &format!("l{i}"))).collect();
        assert_eq!(state.max_log_offset(), 0);
        state.logs = (0..20).map(|i| log("api", &format!("l{i}"))).collect();
        assert_eq!(state.max_log_offset(), 12);
        state.log_offset = 99;
        state.clamp_log_offset();
        assert_eq!(state.log_offset, 12);
    }
}
