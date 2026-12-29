//! Checks that adding `erno-test-utils` never changes how `erno` is compiled.
//!
//! An application links `erno` for `cargo build` and `erno` plus
//! `erno-test-utils` for `cargo test`. If the test helpers switch on a feature
//! that `erno` leaves off in any crate they share, Cargo compiles that crate
//! and everything above it twice. Nothing fails when that happens, builds only
//! get slower, so it needs a test.

use std::collections::{BTreeMap, BTreeSet};
use std::process::Command;

use lets_expect::lets_expect;

type Features = BTreeSet<String>;

/// Enabled features of every crate in a package's normal dependency tree.
fn features_in_tree(package: &str) -> BTreeMap<String, Features> {
    let output = Command::new(env!("CARGO"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .args(["tree", "--package", package, "--no-default-features"])
        .args(["--edges", "normal,no-proc-macro", "--prefix", "none"])
        .args(["--no-dedupe", "--format", "{p}|{f}"])
        .output()
        .expect("run cargo tree");
    assert!(
        output.status.success(),
        "cargo tree failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut crates: BTreeMap<String, Features> = BTreeMap::new();
    for line in String::from_utf8_lossy(&output.stdout).lines() {
        if let Some((name, features)) = line.split_once('|') {
            crates.entry(name.to_string()).or_default().extend(
                features
                    .split(',')
                    .filter(|feature| !feature.is_empty())
                    .map(str::to_string),
            );
        }
    }
    crates
}

/// Crates `erno` uses whose features differ once the test helpers are added.
fn misaligned_crates() -> Vec<String> {
    let with_helpers = features_in_tree("erno-test-utils");
    features_in_tree("erno")
        .into_iter()
        .filter_map(|(name, features)| {
            let tested = with_helpers.get(&name)?;
            (tested != &features).then(|| format!("{name}: {features:?} became {tested:?}"))
        })
        .collect()
}

lets_expect! {
    expect(misaligned_crates()) {
        to compile_the_same_way_with_and_without_test_helpers { equal(Vec::<String>::new()) }
    }

    expect(features_in_tree(package).len()) {
        let package = "erno";

        to finds_the_dependency_tree { be_greater_than(100) }
    }
}
