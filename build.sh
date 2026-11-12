#!/usr/bin/env bash
#
# Build, test, and lint the whole Erno monorepo.
#
#   ./build.sh                build every part
#   ./build.sh api cli        build only those parts
#   ./build.sh test           run the Rust test suites
#   ./build.sh help           list every target
#
# api/, cli/ and error-reporting-types/ are members of one cargo workspace (see
# the root Cargo.toml); app/, admin/ and docs/ are Bun projects. This
# script is the one entry point across all of them.

set -euo pipefail

# Bun 1.4 streaming extraction can miss optional native dependencies.
export BUN_FEATURE_FLAG_DISABLE_STREAMING_INSTALL=1

cd "$(dirname "${BASH_SOURCE[0]}")"

step() { printf '\n\033[1;34m==>\033[0m \033[1m%s\033[0m\n' "$1"; }

# node_modules is gitignored, so install on first use rather than failing.
ensure_node_modules() {
    if [ ! -d "$1/node_modules" ]; then
        step "Installing $1 dependencies"
        (cd "$1" && bun install --frozen-lockfile)
    fi
}

build_api() {
    step "Building api (erno crate)"
    cargo build -p erno --all-features
}

build_cli() {
    step "Building cli (erno binary)"
    cargo build -p erno-cli
}

build_app() {
    ensure_node_modules app
    step "Building app (erno-angular library)"
    # Explicit project name: angular.json has no application project or
    # defaultProject, so a bare `ng build` has nothing to select.
    (cd app && bun run build erno-angular)
}

build_admin() {
    ensure_node_modules admin
    step "Building admin (operator console)"
    (cd admin && bun run build)
}

build_docs() {
    ensure_node_modules docs
    step "Building docs (Astro site)"
    (cd docs && bun run build)
}

run_test() {
    # No database, no I/O: the contract both halves of error reporting agree on.
    step "Testing error-reporting-types"
    cargo test -p erno-error-reporting-types
    # api tests need PostgreSQL at postgres://erno:erno@localhost/erno
    # (api/config/test.toml).
    step "Testing api"
    cargo test -p erno --all-features
    # Without the optional `stripe` and `s3` features: what a lean application builds.
    step "Testing api without optional features"
    cargo test -p erno --no-default-features --features test-utils
    step "Testing cli"
    cargo test -p erno-cli
    ensure_node_modules app
    step "Testing app (erno-angular)"
    (cd app && bun run test)
}

run_check() {
    step "Checking formatting"
    cargo fmt --all --check
    step "Running clippy"
    cargo clippy --workspace --all-features --all-targets -- -D warnings
    step "Running clippy on api without optional features"
    cargo clippy -p erno --no-default-features --features test-utils --all-targets -- -D warnings
}

run_fmt() {
    step "Formatting Rust sources"
    cargo fmt --all
}

run_clean() {
    step "Cleaning build outputs"
    cargo clean
    rm -rf app/dist docs/dist admin/dist
}

usage() {
    cat <<'EOF'
Usage: ./build.sh [target...]

Build targets (all run when no target is given):
  api         Build the erno crate            (cargo build -p erno --all-features)
  cli         Build the erno binary           (cargo build -p erno-cli)
  app         Build the erno-angular library  (cd app  && bun run build erno-angular)
  admin       Build the operator console      (cd admin && bun run build)
  docs        Build the Astro docs site       (cd docs && bun run build)

Other targets:
  test     Run the test suites (Rust suites require PostgreSQL)
  check    cargo fmt --all --check + clippy --workspace -D warnings
  fmt      cargo fmt --all
  clean    cargo clean the workspace, remove all dist directories
  help     Show this message

Targets compose, in the order given:  ./build.sh fmt api test
EOF
}

if [ $# -eq 0 ]; then
    build_api
    build_cli
    build_app
    build_admin
    build_docs
    step "Done"
    exit 0
fi

for target in "$@"; do
    case "$target" in
        api) build_api ;;
        cli) build_cli ;;
        app) build_app ;;
        admin) build_admin ;;
        docs) build_docs ;;
        all) build_api; build_cli; build_app; build_admin; build_docs ;;
        test) run_test ;;
        check) run_check ;;
        fmt) run_fmt ;;
        clean) run_clean ;;
        help | -h | --help) usage; exit 0 ;;
        *)
            echo "Unknown target '$target'." >&2
            echo >&2
            usage >&2
            exit 1
            ;;
    esac
done

step "Done"
