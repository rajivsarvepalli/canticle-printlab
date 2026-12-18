#!/usr/bin/env bash
# The three checks this repo gates on. Run it before pushing.
set -euo pipefail
cd "$(dirname "$0")/.."

echo "build"
cargo build --workspace --locked

echo "test"
cargo test --workspace --locked

echo "clippy"
cargo clippy --workspace --all-targets --locked -- -D warnings

echo "round-trip: generated patterns must parse back through the analyzer"
for a in line-width corners; do
    ./target/debug/printlab sweep "$a" | ./target/debug/printlab features - --flow-ceiling 14 >/dev/null
done

echo "plan: the trace must pick the cheap discriminating test"
out=$(./target/debug/printlab plan)
printf '%s\n' "$out" | grep -q 'RunTest { test: "line_width_strip@1"'
! printf '%s\n' "$out" | grep -q 'full_part_reprint@1", separ'

echo "ok"
