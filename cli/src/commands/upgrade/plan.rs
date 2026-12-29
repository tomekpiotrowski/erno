//! Inventory of Erno-managed packages and the steps that would update them.
//!
//! Targets come from this CLI generation, not a hardcoded "go to 22" script:
//! raising [`TARGET_ANGULAR_MAJOR`] is how the next Erno release moves.

use serde_json::Value as Json;
use toml::{Table, Value};

use crate::version::{erno_angular_tarball_url, erno_tag, ERNO_GIT};

/// Crates an application takes from the Erno repository, always at one tag.
const ERNO_CRATES: [&str; 2] = ["erno", "erno-test-utils"];
const DEPENDENCY_SECTIONS: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

/// Angular major this CLI scaffolds and upgrades toward.
pub const TARGET_ANGULAR_MAJOR: u32 = 22;
/// Ionic major this CLI scaffolds and upgrades toward.
pub const TARGET_IONIC_MAJOR: u32 = 9;

/// Angular 22's Node floor: `^22.22.3 || ^24.15.0 || ^26`.
pub fn node_is_supported(major: u32, minor: u32, patch: u32) -> bool {
    match major {
        22 => minor > 22 || (minor == 22 && patch >= 3),
        24 => minor >= 15,
        26.. => true,
        _ => false,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GitStatus {
    #[default]
    Clean,
    Dirty,
    /// `git` is not on PATH.
    GitMissing,
    /// Directory is not inside a git work tree.
    NotARepo,
}

impl GitStatus {
    pub fn blocking_message(&self) -> Option<&'static str> {
        match self {
            GitStatus::Clean => None,
            GitStatus::Dirty => {
                Some("working tree is dirty — commit or stash, or pass --force")
            }
            GitStatus::GitMissing => {
                Some("git not found — erno upgrade requires git so you can undo; pass --force to skip")
            }
            GitStatus::NotARepo => {
                Some("not a git repository — erno upgrade requires git so you can undo; pass --force to skip")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrateSpec {
    Git { tag: Option<String> },
    Version(String),
    Path(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepKind {
    Angular { dir: String, from_major: u32 },
    Ionic { dir: String, from_major: u32 },
    ErnoAngular { from: String },
    ErnoCrate { spec: CrateSpec },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradeStep {
    pub label: String,
    pub current: String,
    pub target: String,
    pub how: String,
    pub kind: StepKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpgradePlan {
    /// Conditions that refuse execution (Node too old, dirty git).
    pub blocking: Vec<String>,
    pub steps: Vec<UpgradeStep>,
}

impl UpgradePlan {
    pub fn is_current(&self) -> bool {
        self.blocking.is_empty() && self.steps.is_empty()
    }
}

/// Inputs the planner reads. Tests pass fixtures; the command fills this from disk.
#[derive(Debug, Default)]
pub struct ProjectSnapshot {
    pub node: Option<String>,
    pub git: GitStatus,
    pub force: bool,
    pub app_package: Option<String>,
    pub api_cargo: Option<String>,
}

pub fn plan_upgrade(snap: &ProjectSnapshot) -> UpgradePlan {
    let mut blocking = Vec::new();
    if !snap.force {
        if let Some(msg) = snap.git.blocking_message() {
            blocking.push(msg.to_string());
        }
    }
    match parse_node(snap.node.as_deref()) {
        None => blocking.push("Node.js not found — install Node 22.22.3 or later".into()),
        Some((maj, min, pat)) if !node_is_supported(maj, min, pat) => blocking.push(format!(
            "Node.js {maj}.{min}.{pat} is too old — Angular {TARGET_ANGULAR_MAJOR} needs ^22.22.3 || ^24.15.0 || ^26"
        )),
        Some(_) => {}
    }

    let mut steps = Vec::new();
    if let Some(pkg) = snap.app_package.as_deref() {
        steps.extend(scan_app(pkg));
    }
    if let Some(cargo) = snap.api_cargo.as_deref() {
        if let Some(step) = scan_api(cargo) {
            steps.push(step);
        }
    }

    UpgradePlan { blocking, steps }
}

fn scan_app(pkg_json: &str) -> Vec<UpgradeStep> {
    let Ok(pkg) = serde_json::from_str::<Json>(pkg_json) else {
        return Vec::new();
    };
    let mut steps = Vec::new();
    let angular_behind = match dep_major(&pkg, "@angular/core") {
        Some((current, major)) if major < TARGET_ANGULAR_MAJOR => {
            steps.push(angular_step("app", "app", &current, major));
            true
        }
        _ => false,
    };
    let ionic_behind = match dep_major(&pkg, "@ionic/angular") {
        Some((current, major)) if major < TARGET_IONIC_MAJOR => {
            steps.push(UpgradeStep {
                label: "app Ionic".into(),
                current,
                target: format!("{TARGET_IONIC_MAJOR}.x"),
                how: "bun x @ionic/migrate".into(),
                kind: StepKind::Ionic {
                    dir: "app".into(),
                    from_major: major,
                },
            });
            true
        }
        _ => false,
    };
    if let Some(from) = dep_raw(&pkg, "erno-angular") {
        let local = from.starts_with("file:") || from.starts_with('/') || from.starts_with('.');
        let target = erno_angular_tarball_url();
        if !local && (angular_behind || ionic_behind || from != target) {
            steps.push(UpgradeStep {
                label: "app erno-angular".into(),
                current: from.clone(),
                target: target.clone(),
                how: format!("rewrite erno-angular to {target}, then bun install"),
                kind: StepKind::ErnoAngular { from },
            });
        }
    }
    steps
}

fn scan_api(cargo_toml: &str) -> Option<UpgradeStep> {
    let target_tag = erno_tag();
    // One entry can lag behind the others, so report the first that needs work.
    let spec = parse_erno_deps(cargo_toml)
        .into_iter()
        .find(|spec| !is_pinned_to(spec, &target_tag))?;
    let uses_removed_feature = cargo_toml.contains("\"test-utils\"");
    let move_helpers = if uses_removed_feature {
        "; the test helpers moved, so import them from `erno_test_utils` instead of `erno::tests`"
    } else {
        ""
    };
    let replace_entry = if uses_removed_feature {
        ", and replace the `test-utils` feature with `erno-test-utils = { path = \"<checkout>/test-utils\" }`"
    } else {
        ""
    };
    match spec {
        CrateSpec::Path(p) => Some(UpgradeStep {
            label: "api erno".into(),
            current: format!("path = {p}"),
            target: "this checkout".into(),
            how: format!(
                "path dependency — upgrade the erno checkout yourself{replace_entry}{move_helpers}"
            ),
            kind: StepKind::ErnoCrate {
                spec: CrateSpec::Path(p),
            },
        }),
        CrateSpec::Git { tag } => {
            let current = tag.clone().unwrap_or_else(|| "git (unpinned)".into());
            Some(UpgradeStep {
                label: "api erno".into(),
                current,
                target: target_tag.clone(),
                how: format!("pin git tag {target_tag}{move_helpers}"),
                kind: StepKind::ErnoCrate {
                    spec: CrateSpec::Git { tag },
                },
            })
        }
        CrateSpec::Version(v) => Some(UpgradeStep {
            label: "api erno".into(),
            current: v.clone(),
            target: target_tag.clone(),
            how: format!("switch to git tag {target_tag}{move_helpers}"),
            kind: StepKind::ErnoCrate {
                spec: CrateSpec::Version(v),
            },
        }),
    }
}

fn angular_step(label_prefix: &str, dir: &str, current: &str, from_major: u32) -> UpgradeStep {
    let majors: Vec<String> = ((from_major + 1)..=TARGET_ANGULAR_MAJOR)
        .map(|m| m.to_string())
        .collect();
    let n = majors.len();
    let how = if n == 1 {
        format!("ng update @angular/core@{0} @angular/cli@{0}", majors[0])
    } else {
        format!(
            "ng update, {n} majors ({})",
            majors
                .iter()
                .enumerate()
                .map(|(i, m)| {
                    let from = from_major + i as u32;
                    format!("{from}→{m}")
                })
                .collect::<Vec<_>>()
                .join(", ")
        )
    };
    UpgradeStep {
        label: format!("{label_prefix} Angular"),
        current: current.into(),
        target: format!("{TARGET_ANGULAR_MAJOR}.x"),
        how,
        kind: StepKind::Angular {
            dir: dir.into(),
            from_major,
        },
    }
}

pub fn angular_majors(from_major: u32) -> Vec<u32> {
    ((from_major + 1)..=TARGET_ANGULAR_MAJOR).collect()
}

fn dep_raw(pkg: &Json, name: &str) -> Option<String> {
    for section in ["dependencies", "devDependencies"] {
        if let Some(v) = pkg
            .get(section)
            .and_then(|s| s.get(name))
            .and_then(Json::as_str)
        {
            return Some(v.to_string());
        }
    }
    None
}

fn dep_major(pkg: &Json, name: &str) -> Option<(String, u32)> {
    let raw = dep_raw(pkg, name)?;
    let major = parse_major(&raw)?;
    Some((raw, major))
}

/// First numeric component of `^20.2.0`, `~8.8.7`, `20.3.21`, `file:…`.
pub fn parse_major(spec: &str) -> Option<u32> {
    let s = spec.trim();
    if s.starts_with("file:") || s.starts_with("git") || s == "*" {
        return None;
    }
    let digits = s.trim_start_matches(|c: char| !c.is_ascii_digit());
    let major: String = digits.chars().take_while(|c| c.is_ascii_digit()).collect();
    major.parse().ok()
}

/// Pin every `erno` and `erno-test-utils` git or version dependency to `tag`.
///
/// Both crates come from one repository and must match. Other keys, such as
/// `default-features` and `features`, are kept.
///
/// Up to v0.8.0 the test helpers were a `test-utils` feature of `erno`. A
/// `[dev-dependencies]` entry using it becomes `erno-test-utils`, and stays as a
/// second `erno` entry only when it also turns on other features.
pub fn rewrite_erno_to_git_tag(cargo_toml: &str, tag: &str) -> String {
    let mut in_dev_dependencies = false;
    let mut lines: Vec<String> = Vec::new();
    for line in cargo_toml.lines() {
        if line.trim_start().starts_with('[') {
            in_dev_dependencies = line.trim() == "[dev-dependencies]";
        }
        lines.extend(rewrite_erno_line(line, tag, in_dev_dependencies));
    }
    let mut out = lines.join("\n");
    if cargo_toml.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Parse a one-line dependency on one of Erno's crates into its name and keys.
///
/// A plain `erno = "1.2"` reads as `{ version = "1.2" }`. Anything else,
/// including a table spread over several lines, is `None`.
fn parse_erno_line(line: &str) -> Option<(&'static str, Table)> {
    let name = line.split('=').next()?.trim();
    let name = ERNO_CRATES.into_iter().find(|known| *known == name)?;
    match line.parse::<Table>().ok()?.remove(name)? {
        Value::Table(keys) => Some((name, keys)),
        Value::String(version) => Some((
            name,
            Table::from_iter([("version".to_string(), Value::String(version))]),
        )),
        _ => None,
    }
}

fn rewrite_erno_line(line: &str, tag: &str, in_dev_dependencies: bool) -> Vec<String> {
    let Some((name, mut keys)) = parse_erno_line(line) else {
        return vec![line.to_string()];
    };
    if keys.contains_key("path") {
        return vec![line.to_string()];
    }
    let indent = &line[..line.len() - line.trim_start().len()];
    for replaced in ["git", "tag", "version", "branch", "rev"] {
        keys.remove(replaced);
    }

    let mut had_test_utils = false;
    let mut features_left = false;
    if let Some(Value::Array(features)) = keys.get_mut("features") {
        let before = features.len();
        features.retain(|feature| feature.as_str() != Some("test-utils"));
        had_test_utils = features.len() < before;
        features_left = !features.is_empty();
    }
    if had_test_utils && !features_left {
        keys.remove("features");
    }

    let mut lines = Vec::new();
    if !(had_test_utils && in_dev_dependencies) || features_left {
        lines.push(format!("{indent}{}", render_git_dep(name, tag, &keys)));
    }
    if had_test_utils && in_dev_dependencies {
        lines.push(format!(
            "{indent}{}",
            render_git_dep("erno-test-utils", tag, &Table::new())
        ));
    }
    lines
}

fn render_git_dep(name: &str, tag: &str, keys: &Table) -> String {
    let git = ERNO_GIT;
    let extra: String = keys
        .iter()
        .map(|(key, value)| format!(", {key} = {value}"))
        .collect();
    format!(r#"{name} = {{ git = "{git}", tag = "{tag}"{extra} }}"#)
}

pub fn parse_node(raw: Option<&str>) -> Option<(u32, u32, u32)> {
    let s = raw?.trim().trim_start_matches('v');
    let mut parts = s.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts
        .next()
        .and_then(|p| {
            p.chars()
                .take_while(|c| c.is_ascii_digit())
                .collect::<String>()
                .parse()
                .ok()
        })
        .unwrap_or(0);
    Some((major, minor, patch))
}

/// Every dependency on one of Erno's crates, however it is written.
fn parse_erno_deps(cargo_toml: &str) -> Vec<CrateSpec> {
    let Ok(manifest) = cargo_toml.parse::<Table>() else {
        return Vec::new();
    };
    DEPENDENCY_SECTIONS
        .into_iter()
        .filter_map(|section| manifest.get(section)?.as_table())
        .flat_map(|section| ERNO_CRATES.into_iter().filter_map(|name| section.get(name)))
        .filter_map(|dependency| {
            let text = |key: &str| Some(dependency.get(key)?.as_str()?.to_string());
            if let Some(path) = text("path") {
                Some(CrateSpec::Path(path))
            } else if dependency.get("git").is_some() {
                Some(CrateSpec::Git { tag: text("tag") })
            } else {
                text("version")
                    .or_else(|| dependency.as_str().map(str::to_string))
                    .map(CrateSpec::Version)
            }
        })
        .collect()
}

fn is_pinned_to(spec: &CrateSpec, tag: &str) -> bool {
    matches!(spec, CrateSpec::Git { tag: Some(pinned) } if pinned == tag)
}

/// Whether every Erno crate is at `tag` or in a local checkout.
///
/// False after [`rewrite_erno_to_git_tag`] means the manifest has an entry it
/// cannot rewrite, such as one spread over several lines.
pub fn all_erno_deps_pinned(cargo_toml: &str, tag: &str) -> bool {
    parse_erno_deps(cargo_toml)
        .iter()
        .all(|spec| is_pinned_to(spec, tag) || matches!(spec, CrateSpec::Path(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::version::erno_git_dep;
    use lets_expect::lets_expect;

    fn tarball() -> String {
        erno_angular_tarball_url()
    }

    fn app_20() -> String {
        r#"{
      "dependencies": {
        "@angular/core": "^20.3.21",
        "@ionic/angular": "^8.8.7",
        "erno-angular": "^0.0.1"
      }
    }"#
        .into()
    }

    fn app_current() -> String {
        format!(
            r#"{{
      "dependencies": {{
        "@angular/core": "^22.1.3",
        "@ionic/angular": "^9.0.0",
        "erno-angular": "{}"
      }}
    }}"#,
            tarball()
        )
    }

    const API_GIT: &str = r#"
[dependencies]
erno = { git = "https://github.com/tomekpiotrowski/erno" }
"#;

    fn api_git_current() -> String {
        format!(
            r#"
[dependencies]
erno = {{ git = "https://github.com/tomekpiotrowski/erno", tag = "{}" }}
"#,
            erno_tag()
        )
    }

    const API_PATH: &str = r#"
[dependencies]
erno = { path = "/home/me/erno/api" }
"#;

    fn snap() -> ProjectSnapshot {
        ProjectSnapshot {
            node: Some("v22.23.2".into()),
            git: GitStatus::Clean,
            force: false,
            ..ProjectSnapshot::default()
        }
    }

    #[test]
    fn angular_20_app_lists_two_majors_ionic_and_erno_angular() {
        let mut s = snap();
        s.app_package = Some(app_20());
        s.api_cargo = Some(API_GIT.into());
        let plan = plan_upgrade(&s);
        assert!(plan.blocking.is_empty(), "{:?}", plan.blocking);
        let labels: Vec<_> = plan.steps.iter().map(|st| st.label.as_str()).collect();
        assert_eq!(
            labels,
            ["app Angular", "app Ionic", "app erno-angular", "api erno"]
        );
        match &plan.steps[0].kind {
            StepKind::Angular { from_major, dir } => {
                assert_eq!(*from_major, 20);
                assert_eq!(dir, "app");
                assert_eq!(angular_majors(20), vec![21, 22]);
            }
            other => panic!("{other:?}"),
        }
        assert!(plan.steps[0].how.contains("20→21"));
        assert!(plan.steps[0].how.contains("21→22"));
    }

    #[test]
    fn local_file_erno_angular_is_not_a_registry_bump() {
        let mut s = snap();
        s.app_package = Some(
            r#"{
              "dependencies": {
                "@angular/core": "^22.1.3",
                "@ionic/angular": "^9.0.0",
                "erno-angular": "file:/tmp/erno-angular"
              }
            }"#
            .into(),
        );
        let plan = plan_upgrade(&s);
        assert!(plan.steps.is_empty(), "{:?}", plan.steps);
    }

    #[test]
    fn already_current_is_empty() {
        let mut s = snap();
        s.app_package = Some(app_current());
        s.api_cargo = Some(api_git_current());
        let plan = plan_upgrade(&s);
        assert!(plan.blocking.is_empty());
        assert!(plan.steps.is_empty(), "{:?}", plan.steps);
        assert!(plan.is_current());
    }

    #[test]
    fn old_node_blocks() {
        let mut s = snap();
        s.node = Some("v22.17.1".into());
        s.app_package = Some(app_20());
        let plan = plan_upgrade(&s);
        assert_eq!(plan.blocking.len(), 1);
        assert!(plan.blocking[0].contains("too old"));
        // inventory still listed so --dry-run is useful
        assert!(!plan.steps.is_empty());
    }

    #[test]
    fn dirty_git_blocks_unless_force() {
        let mut s = snap();
        s.git = GitStatus::Dirty;
        s.app_package = Some(app_20());
        let plan = plan_upgrade(&s);
        assert!(plan.blocking.iter().any(|b| b.contains("dirty")));
        s.force = true;
        let plan = plan_upgrade(&s);
        assert!(plan.blocking.is_empty());
    }

    #[test]
    fn missing_git_is_not_called_dirty() {
        let mut s = snap();
        s.git = GitStatus::GitMissing;
        let plan = plan_upgrade(&s);
        assert!(plan.blocking.iter().any(|b| b.contains("git not found")));
        assert!(plan.blocking.iter().all(|b| !b.contains("dirty")));
        s.git = GitStatus::NotARepo;
        let plan = plan_upgrade(&s);
        assert!(plan
            .blocking
            .iter()
            .any(|b| b.contains("not a git repository")));
        assert!(plan.blocking.iter().all(|b| !b.contains("dirty")));
        s.force = true;
        let plan = plan_upgrade(&s);
        assert!(plan.blocking.is_empty());
    }

    #[test]
    fn path_erno_is_a_hint_not_cargo_update() {
        let mut s = snap();
        s.api_cargo = Some(API_PATH.into());
        let plan = plan_upgrade(&s);
        assert_eq!(plan.steps.len(), 1);
        assert!(plan.steps[0].how.contains("path dependency"));
        match &plan.steps[0].kind {
            StepKind::ErnoCrate {
                spec: CrateSpec::Path(p),
            } => assert!(p.contains("erno/api")),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn parse_major_strips_caret() {
        assert_eq!(parse_major("^20.3.21"), Some(20));
        assert_eq!(parse_major("~8.8.7"), Some(8));
        assert_eq!(parse_major("22.1.3"), Some(22));
        assert_eq!(parse_major("file:../erno-angular"), None);
    }

    #[test]
    fn node_floor() {
        assert!(!node_is_supported(22, 17, 1));
        assert!(node_is_supported(22, 22, 3));
        assert!(node_is_supported(22, 23, 2));
        assert!(!node_is_supported(24, 2, 0));
        assert!(node_is_supported(24, 15, 0));
        assert!(node_is_supported(26, 0, 0));
        assert!(!node_is_supported(20, 19, 2));
    }

    #[test]
    fn unpinned_git_erno_is_a_tag_pin() {
        let mut s = snap();
        s.api_cargo = Some(API_GIT.into());
        let plan = plan_upgrade(&s);
        assert_eq!(plan.steps.len(), 1);
        assert_eq!(plan.steps[0].target, erno_tag());
        assert!(plan.steps[0].how.contains("pin git tag"));
    }

    /// Shorthand for a dependency line in the form the rewriter prints.
    fn pinned(name: &str, extra: &str) -> String {
        let git = ERNO_GIT;
        format!(r#"{name} = {{ git = "{git}", tag = "v9.9.9"{extra} }}"#)
    }

    /// `OLD` stands for the start of a v0.8.0 git dependency.
    fn old_manifest(text: &str) -> String {
        let old = r#"{ git = "https://github.com/tomekpiotrowski/erno", tag = "v0.8.0""#;
        text.replace("OLD", old)
    }

    fn current(name: &str) -> String {
        format!("{name} = {}", erno_git_dep())
    }

    /// Planned step for an `api/Cargo.toml`: its current version, and whether it
    /// tells the reader to change their test imports.
    fn api_step(cargo_toml: String) -> Option<(String, bool)> {
        let mut s = snap();
        s.api_cargo = Some(cargo_toml);
        let step = plan_upgrade(&s).steps.pop()?;
        Some((step.current, step.how.contains("erno_test_utils")))
    }

    lets_expect! {
        expect(rewrite_erno_to_git_tag(source, "v9.9.9")) {
            let source = &source_text;

            when(source_text = old_manifest("[dependencies]\nerno = OLD }\n")) as an_older_tag {
                to equal(format!("[dependencies]\n{}\n", pinned("erno", "")))
            }
            when(source_text = "erno = \"0.8\"".to_string()) as a_plain_version {
                to equal(pinned("erno", ""))
            }
            when(source_text = old_manifest("  erno = OLD }")) as an_indented_line {
                to equal(format!("  {}", pinned("erno", "")))
            }
            when(source_text = old_manifest("erno = OLD, default-features = false, features = [\"s3\"] }")) as other_keys {
                to equal(pinned("erno", ", default-features = false, features = [\"s3\"]"))
            }
            when(source_text = old_manifest("[dev-dependencies]\nerno-test-utils = OLD }")) as the_test_helper_crate {
                to equal(format!("[dev-dependencies]\n{}", pinned("erno-test-utils", "")))
            }
            when(source_text = old_manifest("[dev-dependencies]\nerno = OLD, default-features = false, features = [\"test-utils\"] }\ntoml = \"0.9\"\n")) as the_removed_feature {
                to equal(format!("[dev-dependencies]\n{}\ntoml = \"0.9\"\n", pinned("erno-test-utils", "")))
            }
            when(source_text = old_manifest("[dev-dependencies]\nerno = OLD, features = [\"test-utils\", \"s3\"] }")) as the_removed_feature_beside_another {
                to equal(format!(
                    "[dev-dependencies]\n{}\n{}",
                    pinned("erno", ", features = [\"s3\"]"),
                    pinned("erno-test-utils", "")
                ))
            }
            when(source_text = old_manifest("[dependencies]\nerno = OLD, features = [\"test-utils\"] }")) as the_removed_feature_outside_dev_dependencies {
                to equal(format!("[dependencies]\n{}", pinned("erno", "")))
            }
            when(source_text = "erno = { path = \"/home/me/erno/api\" }".to_string()) as a_path {
                to equal(source_text.clone())
            }
            when(source_text = "ernout = \"1\"\nerno-other = \"1\"\n# erno = \"1\"\n".to_string()) as unrelated_lines {
                to equal(source_text.clone())
            }
            when(source_text = String::new()) as an_empty_file {
                to equal(String::new())
            }
        }

        expect(all_erno_deps_pinned(cargo_toml, "v9.9.9")) {
            when(cargo_toml = "[dependencies]\nerno = { git = \"x\", tag = \"v9.9.9\" }") as the_right_tag { to be_true }
            when(cargo_toml = "[dependencies]\nerno = { path = \"/e/api\" }") as a_local_checkout { to be_true }
            when(cargo_toml = "[dependencies]\nserde = \"1\"") as no_erno_dependency { to be_true }
            when(cargo_toml = "[dependencies]\nerno = { git = \"x\" }") as no_tag { to be_false }
            when(cargo_toml = "[dependencies]\nerno = { git = \"x\", tag = \"v0.7.0\", features = [\n\"s3\",\n] }") as an_old_tag_over_several_lines { to be_false }
        }

        expect(api_step(cargo_toml)) {
            when(cargo_toml = format!("[dependencies]\n{}\n[dev-dependencies]\n{}", current("erno"), current("erno-test-utils"))) as both_crates_current {
                to be_none
            }
            when(cargo_toml = format!("[dependencies]\n{}\nerno-test-utils = {{ git = \"x\", tag = \"v0.1.0\" }}", current("erno"))) as test_helpers_behind {
                to equal(Some(("v0.1.0".to_string(), false)))
            }
            when(cargo_toml = "[dev-dependencies]\nerno = { git = \"x\", tag = \"v0.7.0\", features = [\"test-utils\"] }".to_string()) as the_removed_feature {
                to equal(Some(("v0.7.0".to_string(), true)))
            }
            when(cargo_toml = "[dev-dependencies]\nerno = { path = \"/e/api\", features = [\"test-utils\"] }".to_string()) as the_removed_feature_in_a_local_checkout {
                to equal(Some(("path = /e/api".to_string(), true)))
            }
            when(cargo_toml = "[dependencies.erno]\ngit = \"x\"\ntag = \"v0.1.0\"".to_string()) as an_entry_in_its_own_table {
                to equal(Some(("v0.1.0".to_string(), false)))
            }
            when(cargo_toml = "[dependencies]\nserde = \"1\"".to_string()) as no_erno_dependency {
                to be_none
            }
        }
    }

    #[test]
    fn dep_raw_falls_back_to_dev_dependencies() {
        let pkg: Json = serde_json::json!({
            "dependencies": { "@angular/core": "^22.0.0" },
            "devDependencies": { "@angular/cli": "^21.0.0" }
        });
        assert_eq!(dep_raw(&pkg, "@angular/cli").as_deref(), Some("^21.0.0"));
    }
}
