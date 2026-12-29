//! Test harness, factories, per-process test databases, and assertions for
//! Erno applications.
//!
//! Add `erno-test-utils` under `[dev-dependencies]` so `cargo test` and
//! `cargo build` compile `erno` with the same feature set.

pub mod assertions;
pub mod setup_test;
pub mod single_thread;
pub mod test_database;

pub use setup_test::{
    bearer, no_fixtures, setup_test, test_boot, unverified_user, verified_user, FixtureLoader,
    TestUtils,
};
pub use single_thread::{require_single_test_thread, resolve_test_threads, ThreadSource};
