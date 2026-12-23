#!/usr/bin/env bash
# The manager's gate, which .github/workflows/manager.yml runs: formatting, lints, tests, and
# the dependency policy for the default build and for the `a11y` feature. Run it in a Kata VM
# (kata-run), not on a laptop: the tests open sockets and draw the window headless.
#
#   crates/manager/check.sh            everything
#   crates/manager/check.sh --no-deny  without cargo-deny (it needs the advisory database)
set -euo pipefail
cd "$(dirname "$0")"

deny=1
[ "${1:-}" = "--no-deny" ] && deny=0

step() { printf '\n== %s\n' "$*"; }

step fmt
cargo fmt --check
step clippy
cargo clippy --locked --all-targets -- -D warnings
step "clippy (a11y)"
cargo clippy --locked --all-targets --features a11y -- -D warnings
step test
# Every failure in one run, not only the first test binary's.
cargo test --locked --no-fail-fast
if [ "$deny" = 1 ]; then
    step "deny"
    cargo deny --manifest-path Cargo.toml --config deny.toml check
    step "deny (a11y: advisories, licenses, sources)"
    cargo deny --manifest-path Cargo.toml --config deny.toml --features a11y check advisories licenses sources
fi
printf '\nRESULT PASS\n'
