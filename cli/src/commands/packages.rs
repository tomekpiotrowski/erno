//! The package manifest (`erno.toml`) and the shared runner behind
//! `erno build`, `erno lint`, and `erno test`.
//!
//! A project declares its packages once, in declaration order, and each package
//! declares the steps for each phase. `erno build`, `erno lint --fix`, and
//! `--jobs 1` run strictly sequentially in declaration order. `erno lint`
//! (without `--fix`) and `erno test` run independent packages concurrently up
//! to `--jobs` / `ERNO_JOBS`, keeping packages that share a `serial_group`
//! sequential in declaration order and deferring `kind = "e2e"` until all
//! non-end-to-end lanes complete. Summary rows always print in declaration
//! order.

use std::collections::HashMap;
use std::fs::read_to_string;
use std::io::{BufRead, BufReader, Read};
use std::iter::once;
use std::num::NonZeroUsize;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, PoisonError};
use std::thread::{available_parallelism, scope, spawn};
use std::time::{Duration, Instant};

use clap::Args;
use serde::Deserialize;

use crate::bun;
use crate::ui::{self, Face, Level, PackageOutput, Row, Stream};

/// Package selection flags, shared by `build`, `lint`, and `test`.
#[derive(Args, Debug, Default)]
pub struct SelectionArgs {
    /// Package from erno.toml (repeatable)
    #[arg(long)]
    pub package: Vec<String>,
    /// Include packages and steps marked `default = false`
    #[arg(long)]
    pub all: bool,
    /// Shorthand for `--package api`
    #[arg(long)]
    pub api: bool,
    /// Shorthand for `--package app`
    #[arg(long)]
    pub app: bool,
    /// Shorthand for `--package e2e`
    #[arg(long)]
    pub e2e: bool,
    /// Skip the e2e package even when it would otherwise run
    #[arg(long)]
    pub no_e2e: bool,
    /// Stop after the first failing package
    #[arg(long)]
    pub fail_fast: bool,
    /// Maximum number of independent packages to run concurrently
    #[arg(
        long,
        short = 'j',
        env = "ERNO_JOBS",
        value_name = "N",
        value_parser = parse_jobs
    )]
    pub jobs: Option<usize>,
    /// Arguments forwarded to the single selected package's steps
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub rest: Vec<String>,
}

/// Parse a `--jobs` or `ERNO_JOBS` string into a positive worker count.
///
/// Rejects zero and non-numeric values before any package or database setup runs.
pub fn parse_jobs(raw: &str) -> Result<usize, String> {
    let trimmed = raw.trim();
    let count = trimmed.parse::<usize>().map_err(|_| {
        format!("invalid --jobs / ERNO_JOBS value '{raw}': expected a positive integer")
    })?;
    if count == 0 {
        return Err("invalid --jobs / ERNO_JOBS value '0': must be at least 1".into());
    }
    Ok(count)
}

/// Resolve effective package concurrency from an optional override and host parallelism.
///
/// Defaults to `min(available / 4, 4).max(2)` so independent packages run in
/// parallel without oversubscribing the machine when tools like Cargo also
/// spawn internal worker threads.
pub fn resolve_jobs(flag: Option<usize>, available: usize) -> Result<usize, String> {
    match flag {
        Some(0) => Err("invalid --jobs / ERNO_JOBS value '0': must be at least 1".into()),
        Some(count) => Ok(count),
        None => Ok((available / 4).clamp(2, 4)),
    }
}

/// Resolve effective package concurrency for the current host.
pub fn resolve_current_jobs(flag: Option<usize>) -> Result<usize, String> {
    let available = available_parallelism().map(NonZeroUsize::get).unwrap_or(1);
    resolve_jobs(flag, available)
}

impl SelectionArgs {
    /// Every package name the flags name explicitly, `--api`-style sugar included.
    fn named(&self) -> Vec<String> {
        let mut names = self.package.clone();
        for (flag, name) in [(self.api, "api"), (self.app, "app"), (self.e2e, "e2e")] {
            if flag && !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
        names
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Build,
    Lint,
    Test,
}

impl Phase {
    pub fn label(self) -> &'static str {
        match self {
            Phase::Build => "build",
            Phase::Lint => "lint",
            Phase::Test => "test",
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Phase::Build => ui::icon::BUILD,
            Phase::Lint => ui::icon::LINT,
            Phase::Test => ui::icon::TEST,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    #[serde(default)]
    package: Vec<Package>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Package {
    pub name: String,
    pub dir: String,
    /// `false` means opt in with `--package <name>` or `--all`.
    #[serde(default = "default_true")]
    pub default: bool,
    /// Ensure the test database exists before this package's test phase.
    #[serde(default)]
    pub database: bool,
    /// Only `"e2e"` is recognised; the CLI orchestrates that one itself.
    #[serde(default)]
    pub kind: Option<String>,
    /// Optional serialization group for concurrent `lint` and `test` runs.
    ///
    /// Packages sharing the same group run sequentially in declaration order
    /// (for example Cargo workspace members sharing `target/.cargo-lock`),
    /// while still running concurrently with other groups and ungrouped
    /// packages.
    #[serde(default)]
    pub serial_group: Option<String>,
    #[serde(default)]
    pub build: Vec<Step>,
    #[serde(default)]
    pub lint: Vec<Step>,
    #[serde(default)]
    pub test: Vec<Step>,
    /// Long-running process for `erno dev`. At most one per package.
    #[serde(default)]
    pub dev: Vec<DevService>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DevService {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    pub url: String,
    /// A binary that must be on `PATH` before this service is started.
    ///
    /// Without it a missing or misnamed binary is a restart loop with the same
    /// spawn error scrolling past, rather than one line naming what to install.
    #[serde(default)]
    pub requires: Option<String>,
    /// Ports to check are free, beyond the one in `url`.
    ///
    /// For a service that listens on more than one: Tempo answers queries on
    /// its `url` but receives OTLP on another port, and a Tempo that came up
    /// without that port bound looks healthy and accepts nothing.
    #[serde(default)]
    pub ports: Vec<u16>,
    /// `false` means opt in with `--all` (naming the package is not enough).
    #[serde(default = "default_true")]
    pub default: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    /// Lint only: the argument vector substituted under `--fix`. A step with no
    /// `fix` runs its check form unchanged.
    #[serde(default)]
    pub fix: Vec<String>,
    /// `false` means opt in with `--package <name>` or `--all`.
    #[serde(default = "default_true")]
    pub default: bool,
}

fn default_true() -> bool {
    true
}

impl Package {
    pub fn steps(&self, phase: Phase) -> &[Step] {
        match phase {
            Phase::Build => &self.build,
            Phase::Lint => &self.lint,
            Phase::Test => &self.test,
        }
    }

    pub fn is_e2e(&self) -> bool {
        self.kind.as_deref() == Some("e2e")
    }
}

impl Step {
    /// The argument vector to run, honouring `--fix` when the step defines one.
    fn resolved_args(&self, fix: bool) -> &[String] {
        if fix && !self.fix.is_empty() {
            &self.fix
        } else {
            &self.args
        }
    }
}

/// Read `erno.toml` from the project root, or fall back to the conventional
/// layout so a freshly scaffolded project works with no manifest at all.
pub fn load_packages(root: &Path) -> Result<Vec<Package>, String> {
    let path = root.join("erno.toml");
    if !path.is_file() {
        return Ok(conventional(root));
    }
    let raw =
        read_to_string(&path).map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let manifest: Manifest =
        toml::from_str(&raw).map_err(|e| format!("failed to parse {}: {e}", path.display()))?;
    validate(&manifest.package)?;
    Ok(manifest.package)
}

fn validate(packages: &[Package]) -> Result<(), String> {
    let mut seen: Vec<&str> = Vec::new();
    for p in packages {
        if p.name.is_empty() || p.dir.is_empty() {
            return Err("each [[package]] needs a non-empty name and dir".into());
        }
        if seen.contains(&p.name.as_str()) {
            return Err(format!("duplicate package '{}'", p.name));
        }
        seen.push(&p.name);
        if let Some(kind) = &p.kind {
            if kind != "e2e" {
                return Err(format!(
                    "package '{}' has unknown kind '{kind}' (only \"e2e\" is recognised)",
                    p.name
                ));
            }
        }
        if let Some(group) = &p.serial_group {
            if group.trim().is_empty() {
                return Err(format!(
                    "package '{}' has an empty serial_group; omit it or provide a non-empty group name",
                    p.name
                ));
            }
        }
        for step in p.build.iter().chain(&p.test) {
            if !step.fix.is_empty() {
                return Err(format!(
                    "package '{}' sets `fix` on a non-lint step; `fix` is lint-only",
                    p.name
                ));
            }
        }
        if p.build
            .iter()
            .chain(&p.lint)
            .chain(&p.test)
            .any(|s| s.command.is_empty())
        {
            return Err(format!(
                "package '{}' has a step with an empty command",
                p.name
            ));
        }
        if p.dev.len() > 1 {
            return Err(format!(
                "package '{}' has more than one [[package.dev]]; one long-running process per package",
                p.name
            ));
        }
        for d in &p.dev {
            if d.command.is_empty() {
                return Err(format!(
                    "package '{}' has a [[package.dev]] with an empty command",
                    p.name
                ));
            }
            if d.url.is_empty() {
                return Err(format!(
                    "package '{}' has a [[package.dev]] with an empty url",
                    p.name
                ));
            }
        }
    }
    Ok(())
}

/// The layout `erno new` scaffolds, for projects without an `erno.toml`.
fn conventional(root: &Path) -> Vec<Package> {
    let mut packages = Vec::new();

    if root.join("api").join("Cargo.toml").is_file() {
        packages.push(rust_package("api", "api"));
    }

    for (name, dir) in [("app", "app"), ("www", "www")] {
        if let Some(package) = javascript_package(root, name, dir) {
            packages.push(package);
        }
    }

    if let Some(dir) = playwright_dir(root) {
        packages.push(Package {
            name: "e2e".into(),
            dir,
            default: true,
            database: true,
            kind: Some("e2e".into()),
            serial_group: None,
            build: Vec::new(),
            lint: Vec::new(),
            test: Vec::new(),
            dev: Vec::new(),
        });
    }

    packages
}

/// A cargo crate laid out the way `erno new` scaffolds them.
fn rust_package(name: &str, dir: &str) -> Package {
    Package {
        name: name.into(),
        dir: dir.into(),
        default: true,
        database: true,
        kind: None,
        serial_group: None,
        build: vec![step("cargo", &["build"])],
        lint: vec![
            lint_step("cargo", &["fmt", "--check"], &["fmt"]),
            lint_step(
                "cargo",
                &["clippy", "--all-targets", "--", "-D", "warnings"],
                &["clippy", "--all-targets", "--fix", "--allow-dirty"],
            ),
        ],
        test: vec![step("cargo", &["test"])],
        dev: Vec::new(),
    }
}

/// A JavaScript project, with each phase gated on the script actually existing — a
/// project without a `lint` script must not grow a step that always fails.
///
/// `None` when there is no package.json, so a layout missing `www/` or
/// `admin/` simply has no such package.
fn javascript_package(root: &Path, name: &str, dir: &str) -> Option<Package> {
    let path = root.join(dir);
    if !path.join("package.json").is_file() {
        return None;
    }
    let mut build = Vec::new();
    if has_script(&path, "build") {
        build.push(step("bun", &["run", "build"]));
    }
    let mut lint = Vec::new();
    if has_script(&path, "lint") {
        lint.push(step("bun", &["run", "lint"]));
    }
    let mut test = Vec::new();
    if has_script(&path, "test:ci") {
        test.push(step("bun", &["run", "test:ci"]));
    } else if has_script(&path, "test") {
        test.push(step("bun", &["run", "test", "--watch=false"]));
    }
    Some(Package {
        name: name.into(),
        dir: dir.into(),
        default: true,
        database: false,
        kind: None,
        serial_group: None,
        build,
        lint,
        test,
        dev: Vec::new(),
    })
}

fn step(command: &str, args: &[&str]) -> Step {
    Step {
        command: command.into(),
        args: args.iter().map(|a| a.to_string()).collect(),
        fix: Vec::new(),
        default: true,
    }
}

fn lint_step(command: &str, args: &[&str], fix: &[&str]) -> Step {
    Step {
        fix: fix.iter().map(|a| a.to_string()).collect(),
        ..step(command, args)
    }
}

fn has_script(dir: &Path, name: &str) -> bool {
    read_to_string(dir.join("package.json"))
        .map(|raw| raw.contains(&format!("\"{name}\"")))
        .unwrap_or(false)
}

/// The directory holding the Playwright config, relative to the project root.
pub fn playwright_dir(root: &Path) -> Option<String> {
    if root.join("e2e").join("playwright.config.ts").is_file() {
        return Some("e2e".into());
    }
    if root.join("playwright.config.ts").is_file() {
        return Some(".".into());
    }
    None
}

pub fn select<'a>(all: &'a [Package], args: &SelectionArgs) -> Result<Vec<&'a Package>, String> {
    let known: Vec<&str> = all.iter().map(|p| p.name.as_str()).collect();
    let named = args.named();
    for asked in &named {
        if !known.contains(&asked.as_str()) {
            return Err(format!(
                "unknown package '{asked}'. Known: {}",
                known.join(", ")
            ));
        }
    }

    let selected: Vec<&Package> = all
        .iter()
        .filter(|p| {
            if args.no_e2e && p.is_e2e() {
                return false;
            }
            if named.is_empty() {
                p.default || args.all
            } else {
                named.contains(&p.name)
            }
        })
        .collect();

    if selected.is_empty() {
        return Err("no packages selected".into());
    }
    if !args.rest.is_empty() && selected.len() != 1 {
        return Err(
            "pass-through arguments require exactly one package (use --package, --api, --app, or --e2e)"
                .into(),
        );
    }
    Ok(selected)
}

/// The steps of one phase that a run should actually execute.
///
/// Only `--all` pulls in `default = false` steps. Naming a package selects the
/// package, not its slow extras: `--package puzzles` should run the test suite,
/// not silently start a multi-minute release build alongside it.
fn steps_to_run(package: &Package, phase: Phase, all: bool) -> Vec<&Step> {
    package
        .steps(phase)
        .iter()
        .filter(|s| s.default || all)
        .collect()
}

#[derive(Debug, Clone, Copy)]
struct IndexedPackage<'a> {
    decl_index: usize,
    package: &'a Package,
}

#[derive(Debug)]
struct PhaseSchedule<'a> {
    lanes: Vec<Vec<IndexedPackage<'a>>>,
    e2e: Vec<IndexedPackage<'a>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PackageRunResult {
    decl_index: usize,
    name: String,
    ok: bool,
    elapsed: Duration,
}

/// Partition selected packages into concurrent lanes and a post-lane end-to-end stage.
///
/// Packages sharing a `serial_group` collapse into one ordered lane at the
/// position of their first appearance, while ungrouped packages each get their
/// own single-package lane. Any `kind = "e2e"` package is deferred to `e2e` so
/// it runs only after all non-end-to-end lanes complete.
fn build_schedule<'a>(selected: &[&'a Package], phase: Phase, all: bool) -> PhaseSchedule<'a> {
    let mut lanes: Vec<Vec<IndexedPackage<'a>>> = Vec::new();
    let mut group_lanes: HashMap<&'a str, usize> = HashMap::new();
    let mut e2e: Vec<IndexedPackage<'a>> = Vec::new();

    for (decl_index, package) in selected.iter().copied().enumerate() {
        let indexed = IndexedPackage {
            decl_index,
            package,
        };
        if package.is_e2e() {
            if phase == Phase::Test || !steps_to_run(package, phase, all).is_empty() {
                e2e.push(indexed);
            }
            continue;
        }
        if steps_to_run(package, phase, all).is_empty() {
            continue;
        }
        if let Some(group) = package.serial_group.as_deref() {
            if let Some(&lane_idx) = group_lanes.get(group) {
                lanes[lane_idx].push(indexed);
            } else {
                let lane_idx = lanes.len();
                group_lanes.insert(group, lane_idx);
                lanes.push(vec![indexed]);
            }
        } else {
            lanes.push(vec![indexed]);
        }
    }

    PhaseSchedule { lanes, e2e }
}

/// Execute scheduled lanes with bounded concurrency, then run end-to-end packages.
///
/// Extracted from [`run_phase`] so bounded parallelism, `serial_group` ordering,
/// end-to-end deferral, `--fail-fast` cancellation, and declaration-order
/// summary sorting can be unit-tested without spawning external tools.
fn execute_schedule<'a, F, E>(
    schedule: &PhaseSchedule<'a>,
    jobs: usize,
    fail_fast: bool,
    run_lane_package: F,
    mut run_e2e_package: E,
) -> Vec<PackageRunResult>
where
    F: Fn(&Package) -> bool + Sync,
    E: FnMut(&Package) -> Option<bool>,
{
    let worker_count = jobs.min(schedule.lanes.len());
    let results = Mutex::new(Vec::new());
    let stop = AtomicBool::new(false);

    if worker_count <= 1 {
        'outer: for lane in &schedule.lanes {
            for item in lane {
                if fail_fast && stop.load(Ordering::Acquire) {
                    break 'outer;
                }
                let started = Instant::now();
                let ok = run_lane_package(item.package);
                results
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .push(PackageRunResult {
                        decl_index: item.decl_index,
                        name: item.package.name.clone(),
                        ok,
                        elapsed: started.elapsed(),
                    });
                if !ok && fail_fast {
                    stop.store(true, Ordering::Release);
                    break 'outer;
                }
            }
        }
    } else {
        let next_lane = AtomicUsize::new(0);
        scope(|s| {
            for _ in 0..worker_count {
                s.spawn(|| loop {
                    if fail_fast && stop.load(Ordering::Acquire) {
                        break;
                    }
                    let lane_idx = next_lane.fetch_add(1, Ordering::Relaxed);
                    let Some(lane) = schedule.lanes.get(lane_idx) else {
                        break;
                    };
                    for item in lane {
                        if fail_fast && stop.load(Ordering::Acquire) {
                            break;
                        }
                        let started = Instant::now();
                        let ok = run_lane_package(item.package);
                        results.lock().unwrap_or_else(PoisonError::into_inner).push(
                            PackageRunResult {
                                decl_index: item.decl_index,
                                name: item.package.name.clone(),
                                ok,
                                elapsed: started.elapsed(),
                            },
                        );
                        if !ok && fail_fast {
                            stop.store(true, Ordering::Release);
                            break;
                        }
                    }
                });
            }
        });
    }

    let mut finished = results.into_inner().unwrap_or_else(PoisonError::into_inner);

    for item in &schedule.e2e {
        if fail_fast && stop.load(Ordering::Acquire) {
            break;
        }
        let started = Instant::now();
        let Some(ok) = run_e2e_package(item.package) else {
            continue;
        };
        finished.push(PackageRunResult {
            decl_index: item.decl_index,
            name: item.package.name.clone(),
            ok,
            elapsed: started.elapsed(),
        });
        if !ok && fail_fast {
            stop.store(true, Ordering::Release);
            break;
        }
    }

    finished.sort_by_key(|r| r.decl_index);
    finished
}

/// Run selected packages strictly sequentially in declaration order.
///
/// For `Phase::Test`, `kind = "e2e"` packages are still deferred until all
/// non-end-to-end packages complete so end-to-end orchestration never starts
/// before unit tests, while returned results remain sorted in declaration order.
fn run_sequential(
    root: &Path,
    selected: &[&Package],
    phase: Phase,
    fix: bool,
    args: &SelectionArgs,
    special: &mut dyn FnMut(&Package) -> Option<bool>,
) -> Vec<PackageRunResult> {
    let mut results: Vec<PackageRunResult> = Vec::new();
    let mut deferred_e2e: Vec<(usize, &Package)> = Vec::new();
    let mut stopped = false;

    for (decl_index, package) in selected.iter().copied().enumerate() {
        if phase == Phase::Test && package.is_e2e() {
            deferred_e2e.push((decl_index, package));
            continue;
        }
        let steps = steps_to_run(package, phase, args.all);
        let package_started = Instant::now();
        let ok = match special(package) {
            Some(handled) => handled,
            None => {
                if steps.is_empty() {
                    continue;
                }
                run_package_steps(
                    root,
                    package,
                    &steps,
                    phase.icon(),
                    fix,
                    &args.rest,
                    OutputMode::Alone,
                )
            }
        };
        results.push(PackageRunResult {
            decl_index,
            name: package.name.clone(),
            ok,
            elapsed: package_started.elapsed(),
        });
        if !ok && args.fail_fast {
            stopped = true;
            break;
        }
    }

    if !stopped {
        for (decl_index, package) in deferred_e2e {
            let steps = steps_to_run(package, phase, args.all);
            let package_started = Instant::now();
            let ok = match special(package) {
                Some(handled) => handled,
                None => {
                    if steps.is_empty() {
                        continue;
                    }
                    run_package_steps(
                        root,
                        package,
                        &steps,
                        phase.icon(),
                        fix,
                        &args.rest,
                        OutputMode::Alone,
                    )
                }
            };
            results.push(PackageRunResult {
                decl_index,
                name: package.name.clone(),
                ok,
                elapsed: package_started.elapsed(),
            });
            if !ok && args.fail_fast {
                break;
            }
        }
    }

    results.sort_by_key(|r| r.decl_index);
    results
}

/// Run one phase across the selected packages.
///
/// `Phase::Build`, `fix == true`, and `jobs == 1` execute sequentially in
/// declaration order. `Phase::Lint` (without `--fix`) and `Phase::Test` with
/// `jobs > 1` execute independent lanes concurrently and flush buffered output
/// per package on completion unless `--verbose` is active.
///
/// `special` gets first refusal on each package; returning `Some(ok)` means it
/// handled the package itself (that is how `erno test` runs the end-to-end
/// orchestration), and `None` falls through to the declared steps.
pub fn run_phase(
    root: &Path,
    selected: &[&Package],
    phase: Phase,
    fix: bool,
    args: &SelectionArgs,
    jobs: usize,
    special: &mut dyn FnMut(&Package) -> Option<bool>,
) -> bool {
    let started = Instant::now();
    let jobs = jobs.max(1);

    let results = if matches!(phase, Phase::Lint | Phase::Test) && !fix && jobs > 1 {
        let schedule = build_schedule(selected, phase, args.all);
        let worker_count = jobs.min(schedule.lanes.len());
        let output = match (worker_count > 1, ui::verbose()) {
            (false, _) => OutputMode::Alone,
            (true, false) => OutputMode::Buffered,
            (true, true) => OutputMode::Interleaved,
        };
        install_shared_modules(root, &schedule);
        execute_schedule(
            &schedule,
            worker_count.max(1),
            args.fail_fast,
            |package| {
                let steps = steps_to_run(package, phase, args.all);
                run_package_steps(root, package, &steps, phase.icon(), fix, &args.rest, output)
            },
            |package| {
                if let Some(handled) = special(package) {
                    return Some(handled);
                }
                let steps = steps_to_run(package, phase, args.all);
                if steps.is_empty() {
                    return None;
                }
                Some(run_package_steps(
                    root,
                    package,
                    &steps,
                    phase.icon(),
                    fix,
                    &args.rest,
                    OutputMode::Alone,
                ))
            },
        )
    } else {
        run_sequential(root, selected, phase, fix, args, special)
    };

    if results.is_empty() {
        ui::info(format!("nothing to {}", phase.label()));
        return true;
    }

    // The summary is the command's result, not narration, so `--quiet` keeps it
    // — which is why it goes through `emit` rather than `ui::ok`/`ui::fail`.
    let rows: Vec<Row> = results
        .iter()
        .map(|result| Row {
            level: if result.ok { Level::Ok } else { Level::Fail },
            label: result.name.clone(),
            detail: Some(ui::fmt_duration(result.elapsed)),
            hint: None,
        })
        .collect();
    ui::emit(Stream::Err, "");
    ui::emit_block(Stream::Err, &ui::render_rows(Face::current(), &rows));

    let total = ui::fmt_duration(started.elapsed());
    let failures = results.iter().filter(|r| !r.ok).count();
    if failures > 0 {
        ui::emit(Stream::Err, "");
        ui::fatal(&format!(
            "{failures} of {} packages failed in {total}",
            results.len()
        ));
        return false;
    }
    ui::finished(
        ui::icon::DONE,
        format!("{} finished in {total}", phase.label()),
    );
    true
}

/// How a package's output reaches the terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutputMode {
    /// Line by line, with nothing else running.
    Alone,
    /// Line by line among other packages, so every row must name its package.
    Interleaved,
    /// In one block once the package finishes.
    Buffered,
}

/// Install missing `node_modules` before any lane starts.
///
/// A package may run tools from another package's `node_modules`, and several
/// may share one directory. Sequential runs get that right by declaration
/// order; concurrent lanes would look for tools that are not there yet, or
/// install into one directory twice.
///
/// A failed install is not final here: the package tries again in its own lane
/// and is reported as failed there.
fn install_shared_modules(root: &Path, schedule: &PhaseSchedule<'_>) {
    let mut scheduled: Vec<&IndexedPackage<'_>> = schedule.lanes.iter().flatten().collect();
    scheduled.sort_by_key(|item| item.decl_index);
    for item in scheduled {
        let dir = root.join(&item.package.dir);
        if dir.join("package.json").is_file() {
            ensure_bun_modules(&dir, &item.package.name);
        }
    }
}

enum OutputSink<'a> {
    Stream,
    /// Streams like `Stream`, but timing rows name their package.
    Interleaved,
    Buffer(&'a mut Vec<(Stream, String)>),
}

fn emit_line(sink: &mut OutputSink<'_>, stream: Stream, label: &str, line: &str) {
    match sink {
        OutputSink::Stream | OutputSink::Interleaved => ui::prefixed(stream, label, line),
        OutputSink::Buffer(lines) => lines.push((stream, line.to_string())),
    }
}

fn run_package_steps(
    root: &Path,
    package: &Package,
    steps: &[&Step],
    icon: &str,
    fix: bool,
    rest: &[String],
    output: OutputMode,
) -> bool {
    if output != OutputMode::Buffered {
        ui::section(icon, &package.name);
        let mut sink = if output == OutputMode::Interleaved {
            OutputSink::Interleaved
        } else {
            OutputSink::Stream
        };
        return run_steps_with_sink(root, package, steps, fix, rest, &mut sink, None);
    }

    let mut lines = Vec::new();
    let mut step_rows = Vec::new();
    let ok = run_steps_with_sink(
        root,
        package,
        steps,
        fix,
        rest,
        &mut OutputSink::Buffer(&mut lines),
        Some(&mut step_rows),
    );
    ui::flush_package_output(&PackageOutput {
        icon,
        package: &package.name,
        lines: &lines,
        step_rows: &step_rows,
    });
    ok
}

fn run_steps_with_sink(
    root: &Path,
    package: &Package,
    steps: &[&Step],
    fix: bool,
    rest: &[String],
    sink: &mut OutputSink<'_>,
    mut buffered_rows: Option<&mut Vec<(bool, String)>>,
) -> bool {
    let dir = root.join(&package.dir);
    if dir.join("package.json").is_file()
        && !ensure_bun_modules_with_sink(&dir, &package.name, sink)
    {
        return false;
    }
    // Sized up front so every step's time sits in the same column, however
    // long the command lines are.
    let labels: Vec<String> = steps
        .iter()
        .map(|step| step_label(step, fix, rest))
        .collect();
    let width = ui::column_width(labels.iter().map(String::as_str));

    let owner = if matches!(sink, OutputSink::Interleaved) {
        format!("[{}] ", package.name)
    } else {
        String::new()
    };

    for (step, label) in steps.iter().zip(&labels) {
        let mut cmd = Command::new(&step.command);
        cmd.args(step.resolved_args(fix))
            .args(rest)
            .current_dir(&dir);

        let started = Instant::now();
        let ok = run_command_with_sink(&mut cmd, &package.name, sink);

        // The step's own output has already scrolled past by now, so this row
        // is what says which step that was and where the time went. A failing
        // one is a result, not narration, so `--quiet` keeps it.
        let text = format!(
            "{owner}{label:<width$}  {}",
            ui::fmt_duration(started.elapsed())
        );
        if let Some(rows) = buffered_rows.as_mut() {
            rows.push((ok, text));
            if !ok {
                return false;
            }
        } else if ok {
            ui::ok(text);
        } else {
            ui::emit(
                Stream::Err,
                &ui::render_row(Face::current(), Level::Fail, &text),
            );
            return false;
        }
    }
    true
}

/// A step as the user would have typed it, for the timing row.
fn step_label(step: &Step, fix: bool, rest: &[String]) -> String {
    once(step.command.clone())
        .chain(step.resolved_args(fix).iter().cloned())
        .chain(rest.iter().cloned())
        .collect::<Vec<_>>()
        .join(" ")
}

/// `node_modules` is gitignored, so install on first use rather than failing.
pub fn ensure_bun_modules(dir: &Path, label: &str) -> bool {
    ensure_bun_modules_with_sink(dir, label, &mut OutputSink::Stream)
}

fn ensure_bun_modules_with_sink(dir: &Path, label: &str, sink: &mut OutputSink<'_>) -> bool {
    if dir.join("node_modules").is_dir() {
        return true;
    }
    if !dir.join("package.json").is_file() {
        emit_line(
            sink,
            Stream::Err,
            label,
            &format!("no package.json in {}", dir.display()),
        );
        return false;
    }
    emit_line(
        sink,
        Stream::Err,
        label,
        &format!("bun install in {}", dir.display()),
    );
    let mut cmd = bun::install(dir);
    let ok = run_command_with_sink(&mut cmd, label, sink);
    if !ok {
        emit_line(
            sink,
            Stream::Err,
            label,
            &format!("bun install failed in {}", dir.display()),
        );
    }
    ok
}

pub fn run_prefixed(cmd: &mut Command, label: &str) -> bool {
    run_command_with_sink(cmd, label, &mut OutputSink::Stream)
}

fn run_command_with_sink(cmd: &mut Command, label: &str, sink: &mut OutputSink<'_>) -> bool {
    ui::apply_child_env(cmd);
    cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            emit_line(sink, Stream::Err, label, &format!("failed to start: {e}"));
            return false;
        }
    };
    let out = child.stdout.take();
    let err = child.stderr.take();

    let status = match sink {
        OutputSink::Stream | OutputSink::Interleaved => scope(|s| {
            if let Some(pipe) = out {
                s.spawn(move || {
                    for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                        ui::prefixed(Stream::Out, label, &line);
                    }
                });
            }
            if let Some(pipe) = err {
                s.spawn(move || {
                    for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                        ui::prefixed(Stream::Err, label, &line);
                    }
                });
            }
            child.wait()
        }),
        OutputSink::Buffer(lines) => {
            let shared = Mutex::new(&mut **lines);
            scope(|s| {
                if let Some(pipe) = out {
                    let shared = &shared;
                    s.spawn(move || {
                        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                            shared
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .push((Stream::Out, line));
                        }
                    });
                }
                if let Some(pipe) = err {
                    let shared = &shared;
                    s.spawn(move || {
                        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
                            shared
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .push((Stream::Err, line));
                        }
                    });
                }
                child.wait()
            })
        }
    };

    match status {
        Ok(exit) => exit.success(),
        Err(e) => {
            emit_line(sink, Stream::Err, label, &format!("wait failed: {e}"));
            false
        }
    }
}

/// Forward a child's pipe, one prefixed line at a time, onto the stream it came
/// from.
pub fn prefix_pipe<R: Read + Send + 'static>(pipe: R, label: &str, stream: Stream) {
    let label = label.to_string();
    spawn(move || {
        let reader = BufReader::new(pipe);
        for line in reader.lines().map_while(Result::ok) {
            ui::prefixed(stream, &label, &line);
        }
    });
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Condvar;
    use std::thread::sleep;

    use clap::Parser;
    use lets_expect::lets_expect;

    use super::*;

    #[derive(Parser)]
    struct TestSelectionCli {
        #[command(flatten)]
        selection: SelectionArgs,
    }

    fn make_pkg(
        name: &str,
        serial_group: Option<&str>,
        kind: Option<&str>,
        phase_steps: (Vec<Step>, Vec<Step>, Vec<Step>),
    ) -> Package {
        Package {
            name: name.into(),
            dir: ".".into(),
            default: true,
            database: false,
            kind: kind.map(str::to_string),
            serial_group: serial_group.map(str::to_string),
            build: phase_steps.0,
            lint: phase_steps.1,
            test: phase_steps.2,
            dev: Vec::new(),
        }
    }

    fn wait_for_count(pair: &(Mutex<usize>, Condvar), target: usize) -> bool {
        let (lock, condvar) = pair;
        let guard = lock.lock().unwrap();
        let (guard, _) = condvar
            .wait_timeout_while(guard, Duration::from_secs(2), |count| *count < target)
            .unwrap();
        *guard >= target
    }

    lets_expect! {
        expect({
            // Every combination of optional scripts, including test:ci precedence.
            for mask in 0..16 {
                let root = temp("bun-scripts");
                let app = root.join("app");
                fs::create_dir_all(&app).unwrap();
                let mut scripts = serde_json::Map::new();
                for (index, name) in ["build", "lint", "test", "test:ci"].iter().enumerate() {
                    if mask & (1 << index) != 0 {
                        scripts.insert((*name).into(), serde_json::Value::String("tool".into()));
                    }
                }
                fs::write(app.join("package.json"), serde_json::json!({"scripts": scripts}).to_string()).unwrap();
                let package = javascript_package(&root, "app", "app").unwrap();
                assert_eq!(package.build.len(), usize::from(mask & 1 != 0));
                assert_eq!(package.lint.len(), usize::from(mask & 2 != 0));
                let expected_test = if mask & 8 != 0 { vec!["run", "test:ci"] }
                    else if mask & 4 != 0 { vec!["run", "test", "--watch=false"] }
                    else { vec![] };
                assert_eq!(package.test.first().map(|s| s.args.iter().map(String::as_str).collect::<Vec<_>>()).unwrap_or_default(), expected_test);
                for step in package.build.iter().chain(&package.lint).chain(&package.test) {
                    assert_eq!(step.command, "bun");
                }
                fs::remove_dir_all(root).unwrap();
            }
            true
        }) to be_true
    }

    fn temp(suffix: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "erno-packages-{}-{}-{suffix}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    fn write_manifest(root: &Path, body: &str) {
        fs::create_dir_all(root).unwrap();
        fs::write(root.join("erno.toml"), body).unwrap();
    }

    const MANIFEST: &str = r#"
[[package]]
name = "puzzles"
dir  = "puzzles"

  [[package.build]]
  command = "./build.sh"

  [[package.lint]]
  command = "cargo"
  args    = ["fmt", "--check"]
  fix     = ["fmt"]

  [[package.test]]
  command = "cargo"
  args    = ["test"]

  [[package.test]]
  command = "cargo"
  args    = ["test", "--release", "--", "--ignored"]
  default = false

[[package]]
name = "app"
dir  = "app"

  [[package.build]]
  command = "npm"
  args    = ["run", "build"]

[[package]]
name = "vision"
dir  = "vision"
default = false

  [[package.test]]
  command = "cargo"
  args    = ["test"]

  [[package.dev]]
  command = "./serve.sh"
  url     = "http://localhost:8765/tools/solve_studio/"
"#;

    #[test]
    fn parses_all_phases_and_keeps_declaration_order() {
        let root = temp("parse");
        write_manifest(&root, MANIFEST);
        let packages = load_packages(&root).unwrap();
        assert_eq!(
            packages.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["puzzles", "app", "vision"]
        );
        let puzzles = &packages[0];
        assert_eq!(puzzles.build.len(), 1);
        assert_eq!(puzzles.build[0].command, "./build.sh");
        assert_eq!(puzzles.lint[0].fix, ["fmt"]);
        assert_eq!(puzzles.test.len(), 2);
        assert!(puzzles.test[0].default);
        assert!(!puzzles.test[1].default);
        assert!(packages[1].test.is_empty());
        let vision = &packages[2];
        assert_eq!(vision.dev.len(), 1);
        assert_eq!(vision.dev[0].command, "./serve.sh");
        assert_eq!(
            vision.dev[0].url,
            "http://localhost:8765/tools/solve_studio/"
        );
        assert!(vision.dev[0].args.is_empty());
        assert!(vision.dev[0].default);
        assert!(packages[0].dev.is_empty());
        assert!(packages[1].dev.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn falls_back_to_conventions_without_a_manifest() {
        let root = temp("conv");
        fs::create_dir_all(root.join("api")).unwrap();
        fs::write(root.join("api/Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        fs::create_dir_all(root.join("app")).unwrap();
        fs::write(
            root.join("app/package.json"),
            "{\"scripts\":{\"test:ci\":\"x\"}}",
        )
        .unwrap();
        fs::create_dir_all(root.join("e2e")).unwrap();
        fs::write(root.join("e2e/playwright.config.ts"), "export default {}\n").unwrap();

        let packages = load_packages(&root).unwrap();
        assert_eq!(
            packages.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["api", "app", "e2e"]
        );
        assert_eq!(packages[0].build[0].args, ["build"]);
        assert_eq!(packages[1].test[0].args, ["run", "test:ci"]);
        assert!(packages[2].is_e2e());
        assert!(packages.iter().all(|p| p.dev.is_empty()));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn default_selection_skips_opt_in_packages() {
        let root = temp("select");
        write_manifest(&root, MANIFEST);
        let packages = load_packages(&root).unwrap();

        let selected = select(&packages, &SelectionArgs::default()).unwrap();
        assert_eq!(
            selected.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["puzzles", "app"]
        );

        let all = select(
            &packages,
            &SelectionArgs {
                all: true,
                ..SelectionArgs::default()
            },
        )
        .unwrap();
        assert_eq!(all.len(), 3);

        let named = select(
            &packages,
            &SelectionArgs {
                package: vec!["vision".into()],
                ..SelectionArgs::default()
            },
        )
        .unwrap();
        assert_eq!(named.len(), 1);
        assert_eq!(named[0].name, "vision");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn unknown_package_lists_known() {
        let root = temp("unknown");
        write_manifest(&root, MANIFEST);
        let packages = load_packages(&root).unwrap();
        let err = select(
            &packages,
            &SelectionArgs {
                package: vec!["nope".into()],
                ..SelectionArgs::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("nope"));
        assert!(err.contains("puzzles"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn only_all_pulls_in_opt_in_steps() {
        let root = temp("steps");
        write_manifest(&root, MANIFEST);
        let packages = load_packages(&root).unwrap();
        let puzzles = &packages[0];

        // Naming the package must not drag in its slow release guard.
        let default_run = steps_to_run(puzzles, Phase::Test, false);
        assert_eq!(default_run.len(), 1);
        assert_eq!(default_run[0].args, ["test"]);

        let full_run = steps_to_run(puzzles, Phase::Test, true);
        assert_eq!(full_run.len(), 2);
        assert_eq!(full_run[1].args, ["test", "--release", "--", "--ignored"]);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn fix_substitutes_args_and_falls_back() {
        let with_fix = lint_step("cargo", &["fmt", "--check"], &["fmt"]);
        assert_eq!(with_fix.resolved_args(false), ["fmt", "--check"]);
        assert_eq!(with_fix.resolved_args(true), ["fmt"]);

        let without_fix = step("bun", &["run", "lint"]);
        assert_eq!(without_fix.resolved_args(true), ["run", "lint"]);
    }

    #[test]
    fn pass_through_requires_one_package() {
        let root = temp("passthrough");
        write_manifest(&root, MANIFEST);
        let packages = load_packages(&root).unwrap();
        let err = select(
            &packages,
            &SelectionArgs {
                rest: vec!["health".into()],
                ..SelectionArgs::default()
            },
        )
        .unwrap_err();
        assert!(err.contains("pass-through"));

        let ok = select(
            &packages,
            &SelectionArgs {
                package: vec!["puzzles".into()],
                rest: vec!["health".into()],
                ..SelectionArgs::default()
            },
        )
        .unwrap();
        assert_eq!(ok.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn sugar_flags_resolve_to_package_names() {
        let root = temp("sugar");
        fs::create_dir_all(root.join("api")).unwrap();
        fs::write(root.join("api/Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        fs::create_dir_all(root.join("app")).unwrap();
        fs::write(root.join("app/package.json"), "{}").unwrap();
        let packages = load_packages(&root).unwrap();
        let selected = select(
            &packages,
            &SelectionArgs {
                api: true,
                ..SelectionArgs::default()
            },
        )
        .unwrap();
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].name, "api");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn no_e2e_drops_the_e2e_package() {
        let root = temp("noe2e");
        fs::create_dir_all(root.join("api")).unwrap();
        fs::write(root.join("api/Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        fs::create_dir_all(root.join("e2e")).unwrap();
        fs::write(root.join("e2e/playwright.config.ts"), "export default {}\n").unwrap();
        let packages = load_packages(&root).unwrap();
        let selected = select(
            &packages,
            &SelectionArgs {
                no_e2e: true,
                ..SelectionArgs::default()
            },
        )
        .unwrap();
        assert_eq!(
            selected.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["api"]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_unknown_kind_and_duplicate_names() {
        let root = temp("bad-kind");
        write_manifest(
            &root,
            "[[package]]\nname = \"x\"\ndir = \"x\"\nkind = \"nope\"\n",
        );
        assert!(load_packages(&root).unwrap_err().contains("unknown kind"));

        let dup = temp("dup");
        write_manifest(
            &dup,
            "[[package]]\nname = \"x\"\ndir = \"a\"\n\n[[package]]\nname = \"x\"\ndir = \"b\"\n",
        );
        assert!(load_packages(&dup).unwrap_err().contains("duplicate"));

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&dup);
    }

    #[test]
    fn rejects_unknown_keys() {
        let root = temp("typo");
        write_manifest(
            &root,
            "[[package]]\nname = \"x\"\ndir = \"x\"\ndefualt = false\n",
        );
        let err = load_packages(&root).unwrap_err();
        assert!(err.contains("defualt"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_fix_on_package_dev() {
        let root = temp("dev-fix");
        write_manifest(
            &root,
            "[[package]]\nname = \"x\"\ndir = \"x\"\n\n  [[package.dev]]\n  command = \"./s\"\n  url = \"http://localhost:1\"\n  fix = [\"x\"]\n",
        );
        let err = load_packages(&root).unwrap_err();
        assert!(err.contains("fix"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn rejects_empty_dev_command_or_url() {
        let root = temp("dev-empty-cmd");
        write_manifest(
            &root,
            "[[package]]\nname = \"x\"\ndir = \"x\"\n\n  [[package.dev]]\n  command = \"\"\n  url = \"http://localhost:1\"\n",
        );
        assert!(load_packages(&root).unwrap_err().contains("empty command"));
        let _ = fs::remove_dir_all(&root);

        let url = temp("dev-empty-url");
        write_manifest(
            &url,
            "[[package]]\nname = \"x\"\ndir = \"x\"\n\n  [[package.dev]]\n  command = \"./s\"\n  url = \"\"\n",
        );
        assert!(load_packages(&url).unwrap_err().contains("empty url"));
        let _ = fs::remove_dir_all(&url);
    }

    #[test]
    fn rejects_two_package_dev_entries() {
        let root = temp("dev-two");
        write_manifest(
            &root,
            "[[package]]\nname = \"x\"\ndir = \"x\"\n\n  [[package.dev]]\n  command = \"./a\"\n  url = \"http://localhost:1\"\n\n  [[package.dev]]\n  command = \"./b\"\n  url = \"http://localhost:2\"\n",
        );
        let err = load_packages(&root).unwrap_err();
        assert!(err.contains("one long-running process"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    fn parse_cli_jobs(argv: &[&str]) -> Result<Option<usize>, String> {
        TestSelectionCli::try_parse_from(argv)
            .map(|cli| cli.selection.jobs)
            .map_err(|e| e.to_string())
    }

    fn verify_serial_group_manifest_parsing() -> (Option<String>, Option<String>) {
        let root = temp("serial-group-valid");
        write_manifest(
            &root,
            r#"
[[package]]
name = "api"
dir = "api"
serial_group = "cargo"

[[package]]
name = "app"
dir = "app"
"#,
        );
        let packages = load_packages(&root).unwrap();
        let _ = fs::remove_dir_all(&root);
        (
            packages[0].serial_group.clone(),
            packages[1].serial_group.clone(),
        )
    }

    fn verify_blank_serial_group_rejected() -> bool {
        let empty_root = temp("serial-group-empty");
        write_manifest(
            &empty_root,
            "[[package]]\nname = \"api\"\ndir = \"api\"\nserial_group = \"\"\n",
        );
        let empty_err = load_packages(&empty_root).unwrap_err();
        let _ = fs::remove_dir_all(&empty_root);

        let blank_root = temp("serial-group-blank");
        write_manifest(
            &blank_root,
            "[[package]]\nname = \"worker\"\ndir = \"worker\"\nserial_group = \"   \"\n",
        );
        let blank_err = load_packages(&blank_root).unwrap_err();
        let _ = fs::remove_dir_all(&blank_root);

        empty_err.contains("api")
            && empty_err.contains("serial_group")
            && blank_err.contains("worker")
            && blank_err.contains("serial_group")
    }

    fn verify_schedule_groups_serial_lanes_and_defers_e2e() -> bool {
        let lint = vec![step("true", &[])];
        let packages = [
            make_pkg("e2e", None, Some("e2e"), (vec![], vec![], vec![])),
            make_pkg(
                "api",
                Some("cargo"),
                None,
                (vec![], lint.clone(), lint.clone()),
            ),
            make_pkg("app", None, None, (vec![], lint.clone(), lint.clone())),
            make_pkg("empty", None, None, (vec![], vec![], vec![])),
            make_pkg(
                "worker",
                Some("cargo"),
                None,
                (vec![], lint.clone(), lint.clone()),
            ),
            make_pkg(
                "docs",
                Some("web"),
                None,
                (vec![], lint.clone(), lint.clone()),
            ),
            make_pkg(
                "tools",
                Some("cargo"),
                None,
                (vec![], lint.clone(), lint.clone()),
            ),
        ];
        let selected: Vec<&Package> = packages.iter().collect();

        let test_schedule = build_schedule(&selected, Phase::Test, false);
        let test_lanes: Vec<Vec<&str>> = test_schedule
            .lanes
            .iter()
            .map(|lane| lane.iter().map(|item| item.package.name.as_str()).collect())
            .collect();
        let test_e2e: Vec<&str> = test_schedule
            .e2e
            .iter()
            .map(|item| item.package.name.as_str())
            .collect();

        // In lint, e2e has no lint steps so it is omitted from the e2e stage.
        let lint_schedule = build_schedule(&selected, Phase::Lint, false);

        test_lanes == vec![vec!["api", "worker", "tools"], vec!["app"], vec!["docs"]]
            && test_e2e == vec!["e2e"]
            && lint_schedule.e2e.is_empty()
    }

    fn verify_bounded_parallel_pool_respects_jobs_limit() -> bool {
        let dummy = vec![step("true", &[])];
        let packages: Vec<Package> = (0..6)
            .map(|i| {
                make_pkg(
                    &format!("pkg{i}"),
                    None,
                    None,
                    (vec![], dummy.clone(), vec![]),
                )
            })
            .collect();
        let selected: Vec<&Package> = packages.iter().collect();
        let schedule = build_schedule(&selected, Phase::Lint, false);

        let active = AtomicUsize::new(0);
        let max_active = AtomicUsize::new(0);
        let entered = (Mutex::new(0usize), Condvar::new());

        let results = execute_schedule(
            &schedule,
            2,
            false,
            |_| {
                let current = active.fetch_add(1, Ordering::SeqCst) + 1;
                max_active.fetch_max(current, Ordering::SeqCst);
                {
                    let mut count = entered.0.lock().unwrap();
                    *count += 1;
                    entered.1.notify_all();
                }
                assert!(wait_for_count(&entered, 2), "lanes did not overlap");
                sleep(Duration::from_millis(15));
                active.fetch_sub(1, Ordering::SeqCst);
                true
            },
            |_| None,
        );

        let names: Vec<String> = results.into_iter().map(|r| r.name).collect();
        max_active.load(Ordering::SeqCst) == 2
            && names == vec!["pkg0", "pkg1", "pkg2", "pkg3", "pkg4", "pkg5"]
    }

    fn verify_serial_group_stays_sequential_and_summary_preserves_declaration_order() -> bool {
        let dummy = vec![step("true", &[])];
        let packages = [
            make_pkg("api", Some("cargo"), None, (vec![], dummy.clone(), vec![])),
            make_pkg("app", None, None, (vec![], dummy.clone(), vec![])),
            make_pkg(
                "worker",
                Some("cargo"),
                None,
                (vec![], dummy.clone(), vec![]),
            ),
            make_pkg("www", None, None, (vec![], dummy.clone(), vec![])),
            make_pkg(
                "tools",
                Some("cargo"),
                None,
                (vec![], dummy.clone(), vec![]),
            ),
        ];
        let selected: Vec<&Package> = packages.iter().collect();
        let schedule = build_schedule(&selected, Phase::Lint, false);

        let cargo_active = AtomicUsize::new(0);
        let cargo_peak = AtomicUsize::new(0);
        let cargo_order = Mutex::new(Vec::new());

        let results = execute_schedule(
            &schedule,
            4,
            false,
            |package| {
                if package.serial_group.as_deref() == Some("cargo") {
                    let now = cargo_active.fetch_add(1, Ordering::SeqCst) + 1;
                    cargo_peak.fetch_max(now, Ordering::SeqCst);
                    cargo_order.lock().unwrap().push(package.name.clone());
                    sleep(Duration::from_millis(15));
                    cargo_active.fetch_sub(1, Ordering::SeqCst);
                } else {
                    sleep(Duration::from_millis(5));
                }
                true
            },
            |_| None,
        );

        let summary_order: Vec<String> = results.into_iter().map(|r| r.name).collect();
        cargo_peak.load(Ordering::SeqCst) == 1
            && *cargo_order.lock().unwrap() == vec!["api", "worker", "tools"]
            && summary_order == vec!["api", "app", "worker", "www", "tools"]
    }

    fn verify_e2e_waits_for_all_lanes_and_summary_keeps_declaration_order() -> bool {
        let dummy = vec![step("true", &[])];
        let packages = [
            make_pkg("e2e", None, Some("e2e"), (vec![], vec![], vec![])),
            make_pkg("slow", None, None, (vec![], vec![], dummy.clone())),
            make_pkg("fast", None, None, (vec![], vec![], dummy.clone())),
        ];
        let selected: Vec<&Package> = packages.iter().collect();
        let schedule = build_schedule(&selected, Phase::Test, false);

        let finished_non_e2e = AtomicUsize::new(0);
        let mut non_e2e_seen_at_e2e_start = 0;

        let results = execute_schedule(
            &schedule,
            2,
            false,
            |package| {
                if package.name == "slow" {
                    sleep(Duration::from_millis(35));
                }
                finished_non_e2e.fetch_add(1, Ordering::SeqCst);
                true
            },
            |_| {
                non_e2e_seen_at_e2e_start = finished_non_e2e.load(Ordering::SeqCst);
                Some(true)
            },
        );

        let names: Vec<String> = results.into_iter().map(|r| r.name).collect();
        non_e2e_seen_at_e2e_start == 2 && names == vec!["e2e", "slow", "fast"]
    }

    fn verify_fail_fast_cancels_remaining_work_and_skips_e2e() -> bool {
        let dummy = vec![step("true", &[])];
        let packages = [
            make_pkg("first", Some("g1"), None, (vec![], vec![], dummy.clone())),
            make_pkg(
                "second_in_g1",
                Some("g1"),
                None,
                (vec![], vec![], dummy.clone()),
            ),
            make_pkg("other", None, None, (vec![], vec![], dummy.clone())),
            make_pkg("queued_lane", None, None, (vec![], vec![], dummy.clone())),
            make_pkg("e2e", None, Some("e2e"), (vec![], vec![], vec![])),
        ];
        let selected: Vec<&Package> = packages.iter().collect();
        let schedule = build_schedule(&selected, Phase::Test, false);

        let started_names = Mutex::new(Vec::new());
        let mut e2e_ran = false;
        let first_failed = (Mutex::new(0usize), Condvar::new());

        let results = execute_schedule(
            &schedule,
            2,
            true,
            |package| {
                started_names.lock().unwrap().push(package.name.clone());
                if package.name == "first" {
                    let mut count = first_failed.0.lock().unwrap();
                    *count = 1;
                    first_failed.1.notify_all();
                    return false;
                }
                if package.name == "other" {
                    // Hold worker 2 until `first` fails so `queued_lane` is never picked up.
                    assert!(wait_for_count(&first_failed, 1));
                    sleep(Duration::from_millis(20));
                }
                true
            },
            |_| {
                e2e_ran = true;
                Some(true)
            },
        );

        let ran = started_names.into_inner().unwrap();
        !e2e_ran
            && !ran.contains(&"second_in_g1".to_string())
            && !ran.contains(&"queued_lane".to_string())
            && results.iter().any(|r| r.name == "first" && !r.ok)
    }

    fn verify_without_fail_fast_e2e_still_runs_after_failure() -> bool {
        let dummy = vec![step("true", &[])];
        let packages = [
            make_pkg("api", None, None, (vec![], vec![], dummy.clone())),
            make_pkg("app", None, None, (vec![], vec![], dummy.clone())),
            make_pkg("e2e", None, Some("e2e"), (vec![], vec![], vec![])),
        ];
        let selected: Vec<&Package> = packages.iter().collect();
        let schedule = build_schedule(&selected, Phase::Test, false);

        let mut e2e_ran = false;
        let results = execute_schedule(
            &schedule,
            2,
            false,
            |package| package.name != "api",
            |_| {
                e2e_ran = true;
                Some(true)
            },
        );

        let summary: Vec<(&str, bool)> = results.iter().map(|r| (r.name.as_str(), r.ok)).collect();
        e2e_ran && summary == vec![("api", false), ("app", true), ("e2e", true)]
    }

    fn verify_buffered_command_captures_stdout_and_stderr() -> bool {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo out-line; echo err-line >&2"]);
        let mut lines = Vec::new();
        let ok = run_command_with_sink(&mut cmd, "api", &mut OutputSink::Buffer(&mut lines));
        ok && lines.contains(&(Stream::Out, "out-line".to_string()))
            && lines.contains(&(Stream::Err, "err-line".to_string()))
    }

    fn verify_build_fix_and_jobs_one_stay_sequential_in_declaration_order() -> bool {
        let root = temp("sequential-modes");
        fs::create_dir_all(&root).unwrap();
        let log = root.join("order.log");
        let append = |name: &str| {
            step(
                "sh",
                &["-c", &format!("printf '%s\n' {name} >> {}", log.display())],
            )
        };
        let packages = [
            make_pkg(
                "api",
                Some("cargo"),
                None,
                (vec![append("api")], vec![append("api")], vec![]),
            ),
            make_pkg(
                "app",
                None,
                None,
                (vec![append("app")], vec![append("app")], vec![]),
            ),
            make_pkg(
                "worker",
                Some("cargo"),
                None,
                (vec![append("worker")], vec![append("worker")], vec![]),
            ),
        ];
        let selected: Vec<&Package> = packages.iter().collect();
        let args = SelectionArgs::default();

        let build_ok = run_phase(&root, &selected, Phase::Build, false, &args, 4, &mut |_| {
            None
        });
        let build_order = read_to_string(&log).unwrap();
        fs::write(&log, "").unwrap();

        let fix_ok = run_phase(&root, &selected, Phase::Lint, true, &args, 4, &mut |_| None);
        let fix_order = read_to_string(&log).unwrap();
        fs::write(&log, "").unwrap();

        let jobs_one_ok = run_phase(&root, &selected, Phase::Lint, false, &args, 1, &mut |_| {
            None
        });
        let jobs_one_order = read_to_string(&log).unwrap();

        let _ = fs::remove_dir_all(&root);
        build_ok
            && fix_ok
            && jobs_one_ok
            && build_order == "api\napp\nworker\n"
            && fix_order == "api\napp\nworker\n"
            && jobs_one_order == "api\napp\nworker\n"
    }

    /// `types` runs a tool out of `app/node_modules`, which only exists once
    /// `app` is installed. The install script leaves the tool behind only after
    /// a pause, so a lane that did not wait would fail.
    fn run_with_tool_from_a_package_not_yet_installed() -> bool {
        let root = temp("shared-node-modules");
        fs::create_dir_all(root.join("app")).unwrap();
        fs::create_dir_all(root.join("types")).unwrap();
        fs::write(
            root.join("app/package.json"),
            r#"{"name":"app","version":"1.0.0","scripts":{"postinstall":"sleep 0.3 && mkdir -p node_modules && touch node_modules/tool"}}"#,
        )
        .unwrap();
        let lint = |script: &str| (vec![], vec![step("sh", &["-c", script])], vec![]);
        let mut app = make_pkg("app", None, None, lint("test -f node_modules/tool"));
        app.dir = "app".into();
        let mut types = make_pkg(
            "types",
            None,
            None,
            lint("test -f ../app/node_modules/tool"),
        );
        types.dir = "types".into();

        let ok = run_phase(
            &root,
            &[&app, &types],
            Phase::Lint,
            false,
            &SelectionArgs::default(),
            4,
            &mut |_| None,
        );
        let _ = fs::remove_dir_all(&root);
        ok
    }

    fn verify_run_phase_test_skips_e2e_under_fail_fast() -> bool {
        let root = temp("test-phase-fail-fast");
        fs::create_dir_all(&root).unwrap();
        let packages = [
            make_pkg("e2e", None, Some("e2e"), (vec![], vec![], vec![])),
            make_pkg(
                "bad",
                None,
                None,
                (vec![], vec![], vec![step("sh", &["-c", "exit 1"])]),
            ),
            make_pkg(
                "good",
                None,
                None,
                (vec![], vec![], vec![step("sh", &["-c", "exit 0"])]),
            ),
        ];
        let selected: Vec<&Package> = packages.iter().collect();
        let args = SelectionArgs {
            fail_fast: true,
            ..SelectionArgs::default()
        };
        let mut e2e_called = false;
        let ok = run_phase(&root, &selected, Phase::Test, false, &args, 2, &mut |pkg| {
            if pkg.is_e2e() {
                e2e_called = true;
                Some(true)
            } else {
                None
            }
        });
        let _ = fs::remove_dir_all(&root);
        !ok && !e2e_called
    }

    lets_expect! {
        expect(parse_jobs(raw)) {
            when(raw = "1") as minimum_valid { to equal(Ok(1)) }
            when(raw = "4") as typical_valid { to equal(Ok(4)) }
            when(raw = " 6 ") as padded_valid { to equal(Ok(6)) }
            when(raw = "0") as zero_rejected { to be_err }
            when(raw = "-1") as negative_rejected { to be_err }
            when(raw = "abc") as non_numeric_rejected { to be_err }
            when(raw = "") as empty_rejected { to be_err }
            when(raw = "   ") as whitespace_rejected { to be_err }
        }

        expect(resolve_jobs(flag, available)) {
            when(flag = Some(1), available = 32) as explicit_one { to equal(Ok(1)) }
            when(flag = Some(8), available = 4) as explicit_override { to equal(Ok(8)) }
            when(flag = Some(0), available = 16) as explicit_zero_rejected { to be_err }
            when(flag = None, available = 0) as default_floor_on_zero { to equal(Ok(2)) }
            when(flag = None, available = 1) as default_floor_on_single_core { to equal(Ok(2)) }
            when(flag = None, available = 4) as default_floor_on_four_cores { to equal(Ok(2)) }
            when(flag = None, available = 8) as default_two_on_eight_cores { to equal(Ok(2)) }
            when(flag = None, available = 12) as default_three_on_twelve_cores { to equal(Ok(3)) }
            when(flag = None, available = 16) as default_cap_on_sixteen_cores { to equal(Ok(4)) }
            when(flag = None, available = 64) as default_cap_on_many_cores { to equal(Ok(4)) }
        }

        expect(parse_cli_jobs(argv)) {
            when(argv = &["erno"]) as omitted_flag { to equal(Ok(None)) }
            when(argv = &["erno", "--jobs", "3"]) as long_flag { to equal(Ok(Some(3))) }
            when(argv = &["erno", "-j", "2"]) as short_flag { to equal(Ok(Some(2))) }
            when(argv = &["erno", "--jobs", "0"]) as cli_zero_rejected { to be_err }
            when(argv = &["erno", "-j", "0"]) as cli_short_zero_rejected { to be_err }
            when(argv = &["erno", "--jobs", "fast"]) as cli_non_numeric_rejected { to be_err }
        }

        expect(run_with_tool_from_a_package_not_yet_installed()) { to be_true }

        expect(verify_serial_group_manifest_parsing()) {
            when serial_group_manifest_parsing { to equal((Some("cargo".to_string()), None)) }
        }

        expect(verify_blank_serial_group_rejected()) {
            when blank_serial_group_rejected { to be_true }
        }

        expect(verify_schedule_groups_serial_lanes_and_defers_e2e()) {
            when schedule_groups_serial_lanes_and_defers_e2e { to be_true }
        }

        expect(verify_bounded_parallel_pool_respects_jobs_limit()) {
            when bounded_parallel_pool_respects_jobs_limit { to be_true }
        }

        expect(verify_serial_group_stays_sequential_and_summary_preserves_declaration_order()) {
            when serial_group_stays_sequential_and_summary_preserves_declaration_order {
                to be_true
            }
        }

        expect(verify_e2e_waits_for_all_lanes_and_summary_keeps_declaration_order()) {
            when e2e_waits_for_all_lanes_and_summary_keeps_declaration_order { to be_true }
        }

        expect(verify_fail_fast_cancels_remaining_work_and_skips_e2e()) {
            when fail_fast_cancels_remaining_work_and_skips_e2e { to be_true }
        }

        expect(verify_without_fail_fast_e2e_still_runs_after_failure()) {
            when without_fail_fast_e2e_still_runs_after_failure { to be_true }
        }

        expect(verify_buffered_command_captures_stdout_and_stderr()) {
            when buffered_command_captures_stdout_and_stderr { to be_true }
        }

        expect(verify_build_fix_and_jobs_one_stay_sequential_in_declaration_order()) {
            when build_fix_and_jobs_one_stay_sequential_in_declaration_order { to be_true }
        }

        expect(verify_run_phase_test_skips_e2e_under_fail_fast()) {
            when run_phase_test_skips_e2e_under_fail_fast { to be_true }
        }
    }
}
