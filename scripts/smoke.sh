#!/usr/bin/env bash
# The gates this repo holds itself to. Run it before pushing.
#
# Everything here runs with no printer, no camera and no API key. The web service
# is started for real, on a spare port, and asked questions over a socket —
# because "it compiles" is not usually what is broken.
set -euo pipefail
cd "$(dirname "$0")/.."

PORT=${PORT:-18777}
BIN=./target/debug/printlab

echo "build"
cargo build --workspace --locked

echo "test"
cargo test --workspace --locked | grep -E '^test result' | awk -F'[ ;]' '{t+=$4} END {print "  " t " tests"}'

echo "clippy"
cargo clippy --workspace --all-targets --locked -- -D warnings

echo "round-trip: generated patterns must parse back through the analyzer"
for a in line-width corners; do
    $BIN sweep "$a" | $BIN features - --flow-ceiling 14 >/dev/null
done

echo "plan: the trace must pick the cheap discriminating test"
out=$($BIN plan)
printf '%s\n' "$out" | grep -q 'RunTest { test: "line_width_strip@1"'
! printf '%s\n' "$out" | grep -q 'full_part_reprint@1", separ'

echo "orca: the catalog resolves aliases and refuses inventions"
$BIN orca --key flow | grep -q '"key": "filament_flow_ratio"'
$BIN orca --key pa | grep -q '"key": "pressure_advance"'
if $BIN orca --key warp_speed >/dev/null 2>&1; then
    echo "  FAIL: an invented setting resolved"; exit 1
fi
[ "$($BIN orca --json | grep -c '"key"')" -gt 40 ] || { echo "  FAIL: catalog too small"; exit 1; }

echo "pipes: quitting the reader must not panic the writer"
set -o pipefail
$BIN orca | head -2 >/dev/null
$BIN plan | grep -q RunTest
$BIN sweep line-width | head -1 >/dev/null
set +o pipefail

echo "evidence: a file digests to kilobytes, not the file"
ev=$($BIN diagnose --gcode examples/patterns/corner_grid.gcode --no-llm --flow-ceiling 14 2>/dev/null)
printf '%s' "$ev" | grep -q '"max_observed_mm3_s"'
printf '%s' "$ev" | grep -q '"worst_layers"'
printf '%s' "$ev" | grep -q '"state": null'   # no printer, so no printer claims
bytes=$(printf '%s' "$ev" | wc -c | tr -d ' ')
[ "$bytes" -lt 8000 ] || { echo "  FAIL: evidence is ${bytes} bytes"; exit 1; }
echo "  ${bytes} bytes of evidence for a $(wc -c < examples/patterns/corner_grid.gcode | tr -d ' ')-byte program"

echo "static: the page's script parses, and every element it wants exists"
if command -v node >/dev/null 2>&1; then
    node --check crates/pl-web/static/app.js
else
    echo "  (no node here: skipping the syntax check)"
fi
missing=0
for id in $(grep -o '\$("[a-z-]*")' crates/pl-web/static/app.js | sed 's/.*("\(.*\)")/\1/' | sort -u); do
    if ! grep -q "id=\"$id\"" crates/pl-web/static/index.html; then
        echo "  FAIL: app.js reaches for #$id and index.html has no such element"
        missing=1
    fi
done
[ "$missing" = "0" ] || exit 1
echo "  $(grep -o '\$("[a-z-]*")' crates/pl-web/static/app.js | sort -u | wc -l | tr -d ' ') element ids resolve"

echo "serve: the service answers over a real socket"
# The overlay path must be set before the server starts: the registry resolves it
# once at load, which is exactly what a container does.
SETTINGS=/tmp/printlab-settings-$$.json
rm -f "$SETTINGS"
export PRINTLAB_SETTINGS="$SETTINGS"
export PRINTLAB_PRINTERS="smoke=http://127.0.0.1:1" \
       PRINTLAB_LLM_BASE_URL="http://127.0.0.1:1/v1" \
       PRINTLAB_MODEL="smoke-vl" \
       PRINTLAB_LLM_API_KEY="sk-smoke-secret" \
       PRINTLAB_BIND="127.0.0.1:${PORT}" \
       PRINTLAB_RECORD=off
$BIN serve >/tmp/printlab-smoke.log 2>&1 &
SERVER=$!
trap 'kill $SERVER 2>/dev/null || true' EXIT
for _ in $(seq 1 50); do
    curl -fsS "http://127.0.0.1:${PORT}/healthz" >/dev/null 2>&1 && break
    sleep 0.1
done

$BIN ping "http://127.0.0.1:${PORT}/healthz"
curl -fsS "http://127.0.0.1:${PORT}/" | grep -q 'id="diagnose"'
curl -fsS "http://127.0.0.1:${PORT}/app.js" | grep -q 'api/diagnose'
curl -fsS "http://127.0.0.1:${PORT}/style.css" | grep -q -- '--accent'
curl -fsS "http://127.0.0.1:${PORT}/api/config" | grep -q '"model":"smoke-vl"'
curl -fsS "http://127.0.0.1:${PORT}/api/config" | grep -q '"recording":null'
for route in /api/config /api/settings /api/doctor; do
    if curl -fsS "http://127.0.0.1:${PORT}${route}" | grep -q 'sk-smoke-secret'; then
        echo "  FAIL: ${route} leaked the model api key"; exit 1
    fi
done
curl -fsS "http://127.0.0.1:${PORT}/" | grep -q 'id="view-settings"'
curl -fsS "http://127.0.0.1:${PORT}/" | grep -q 'id="printer-list"'
curl -fsS "http://127.0.0.1:${PORT}/" | grep -q 'id="prints"'

echo "console: settings saved from the browser take effect without a restart"
body=$(printf '{"printers":[{"name":"second","label":"Second","url":"http://127.0.0.1:2","nozzle_mm":0.6,"max_volumetric_speed_mm3_s":18}],"llm":{"base_url":"http://127.0.0.1:1/v1","model":"saved-by-ui","api_key":"sk-saved","samples":5}}')
curl -fsS -X POST "http://127.0.0.1:${PORT}/api/settings" -H 'content-type: application/json'     -d "$body" | grep -q '"has_saved_settings":true'
curl -fsS "http://127.0.0.1:${PORT}/api/config" | grep -q '"model":"saved-by-ui"'
curl -fsS "http://127.0.0.1:${PORT}/api/config" | grep -q '"label":"Second"'
if curl -fsS "http://127.0.0.1:${PORT}/api/settings" | grep -q 'sk-saved'; then
    echo "  FAIL: a saved key came back over HTTP"; exit 1
fi
[ -f "$SETTINGS" ] || { echo "  FAIL: the overlay was not written"; exit 1; }
# `stat -f` means "filesystem stats" on GNU coreutils and "the file" on BSD, so
# the two have to be chosen by OS rather than tried in sequence.
if [ "$(uname)" = "Darwin" ]; then
    perms=$(stat -f '%Lp' "$SETTINGS")
else
    perms=$(stat -c '%a' "$SETTINGS")
fi
[ "$perms" = "600" ] || { echo "  FAIL: settings file is mode $perms, want 600"; exit 1; }
# A rejected save must leave the running config alone.
code=$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:${PORT}/api/settings" \
    -H 'content-type: application/json' -d '{"llm":{"samples":99}}')
[ "$code" = "400" ] || { echo "  FAIL: 99 samples -> $code"; exit 1; }
curl -fsS "http://127.0.0.1:${PORT}/api/config" | grep -q '"model":"saved-by-ui"'
curl -fsS -X POST "http://127.0.0.1:${PORT}/api/settings/reset" | grep -q '"has_saved_settings":false'
curl -fsS "http://127.0.0.1:${PORT}/api/config" | grep -q '"model":"smoke-vl"'
[ ! -f "$SETTINGS" ] || { echo "  FAIL: reset left the overlay behind"; exit 1; }
trap 'kill $SERVER 2>/dev/null || true; rm -f "$SETTINGS" /tmp/printlab-history.out' EXIT

echo "console: connection tests and print history report honestly"
curl -fsS -X POST "http://127.0.0.1:${PORT}/api/settings/test/printer" \
    -H 'content-type: application/json' -d '{"url":"not a url"}' | grep -q '"ok":false'
curl -fsS -X POST "http://127.0.0.1:${PORT}/api/settings/test/llm" \
    -H 'content-type: application/json' -d '{"base_url":"http://127.0.0.1:1/v1","model":"x"}' | grep -q '"ok":false'
# "smoke" is the env printer, permanently unreachable: the point is that the
# history endpoint is the documented Moonraker route and a dead printer is a 502.
code=$(curl -s -o /tmp/printlab-history.out -w '%{http_code}' \
    "http://127.0.0.1:${PORT}/api/printers/smoke/history?limit=5")
[ "$code" = "502" ] || { echo "  FAIL: history of an unreachable printer -> $code"; exit 1; }
grep -q 'server/history/jobs' /tmp/printlab-history.out \
    || { echo "  FAIL: the history URL is not the documented one"; exit 1; }

echo "serve: a container with nothing in it comes up and says what it needs"
# The fresh-container path, which is also how the console gets used at all: no
# printers, no model, no config file. It must serve the page (that is where the
# setup happens), refuse to answer in words that name the fix, and become ready
# as the console saves. A crash loop here makes the product unusable until you
# edit a file inside the container — the exact thing the settings panel replaced.
EMPTY_PORT=$((PORT + 7))
EMPTY=/tmp/printlab-empty-$$.json
rm -f "$EMPTY"
# $BIN is relative to the repo, and this one runs from /tmp so it cannot see
# ./config/printlab.json either — which is the state being tested.
BIN_ABS="$(cd "$(dirname "$BIN")" && pwd)/$(basename "$BIN")"
( cd /tmp && exec env -u PRINTLAB_PRINTERS -u PRINTLAB_LLM_BASE_URL -u PRINTLAB_MODEL \
    -u PRINTLAB_RECORD PRINTLAB_SETTINGS="$EMPTY" \
    PRINTLAB_BIND="127.0.0.1:${EMPTY_PORT}" "$BIN_ABS" serve \
    >/tmp/printlab-empty.log 2>&1 ) &
EMPTY_SERVER=$!
trap 'kill $SERVER $EMPTY_SERVER 2>/dev/null || true; rm -f "$SETTINGS" "$EMPTY"' EXIT
for _ in $(seq 1 50); do
    curl -fsS "http://127.0.0.1:${EMPTY_PORT}/healthz" >/dev/null 2>&1 && break
    sleep 0.1
done
curl -fsS "http://127.0.0.1:${EMPTY_PORT}/" | grep -q 'id="diagnose"' || {
    echo "  FAIL: an unconfigured service did not serve the page"; cat /tmp/printlab-empty.log; exit 1; }
curl -fsS "http://127.0.0.1:${EMPTY_PORT}/healthz" | grep -q '"ready":false'
curl -fsS "http://127.0.0.1:${EMPTY_PORT}/api/config" | grep -q 'no printers yet'
grep -q 'note: no printers' /tmp/printlab-empty.log || {
    echo "  FAIL: startup did not say the fleet is empty"; cat /tmp/printlab-empty.log; exit 1; }
grep -q 'note: no model endpoint' /tmp/printlab-empty.log || {
    echo "  FAIL: startup did not say the endpoint is missing"; exit 1; }

code=$(curl -s -o /tmp/printlab-refused.out -w '%{http_code}' -X POST \
    "http://127.0.0.1:${EMPTY_PORT}/api/diagnose" -H 'content-type: application/json' \
    -d '{"printer":"nobody","filename":"benchy.gcode"}')
[ "$code" = "412" ] || { echo "  FAIL: unconfigured diagnose -> $code"; cat /tmp/printlab-refused.out; exit 1; }
grep -q 'model endpoint' /tmp/printlab-refused.out || {
    echo "  FAIL: the refusal does not name the model: $(cat /tmp/printlab-refused.out)"; exit 1; }

# Set the model only: the complaint must move to the fleet, not stay on the model.
curl -fsS -X POST "http://127.0.0.1:${EMPTY_PORT}/api/settings" -H 'content-type: application/json' \
    -d '{"llm":{"base_url":"http://127.0.0.1:1/v1","model":"half-configured"}}' >/dev/null
curl -s -X POST "http://127.0.0.1:${EMPTY_PORT}/api/diagnose" -H 'content-type: application/json' \
    -d '{"printer":"nobody","filename":"benchy.gcode"}' | grep -q 'no printers configured' || {
    echo "  FAIL: with a model set it should complain about printers instead"; exit 1; }

# Finish the setup the way a person would, in the same process, no restart.
curl -fsS -X POST "http://127.0.0.1:${EMPTY_PORT}/api/settings" -H 'content-type: application/json' \
    -d '{"printers":[{"name":"voron","url":"http://127.0.0.1:1"}]}' >/dev/null
curl -fsS "http://127.0.0.1:${EMPTY_PORT}/healthz" | grep -q '"ready":true'
curl -fsS "http://127.0.0.1:${EMPTY_PORT}/api/config" | grep -q '"model":"half-configured"'
curl -fsS "http://127.0.0.1:${EMPTY_PORT}/api/config" | grep -q '"label":"voron"'
# A program handed over directly needs no fleet, and that must stay true.
curl -fsS "http://127.0.0.1:${EMPTY_PORT}/api/config" >/dev/null && \
    $BIN ping "http://127.0.0.1:${EMPTY_PORT}/healthz" | grep -q '1 printer(s)'
kill $EMPTY_SERVER 2>/dev/null || true
rm -f "$EMPTY" /tmp/printlab-refused.out

echo "serve: bad input is refused before a model call"
code=$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:${PORT}/api/diagnose" \
    -H 'content-type: application/json' -d '{"gcode":"G1 X1 F600","images":[{"name":"x.pdf","data":"JVBERi0xLjQ="}]}')
[ "$code" = "400" ] || { echo "  FAIL: a PDF as an image -> $code"; exit 1; }
code=$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:${PORT}/api/diagnose" \
    -H 'content-type: application/json' -d '{"gcode":"G1 X1 F600"}')
[ "$code" = "502" ] || { echo "  FAIL: an unreachable model should 502, got $code"; exit 1; }
code=$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:${PORT}/api/printers/smoke/start" \
    -H 'content-type: application/json' -d '{"filename":"benchy.gcode"}')
[ "$code" = "403" ] || { echo "  FAIL: print-start without opt-in -> $code"; exit 1; }
code=$(curl -s -o /dev/null -w '%{http_code}' -X POST "http://127.0.0.1:${PORT}/api/diagnose" \
    -H 'content-type: application/json' -d '{oops')
[ "$code" = "400" ] || { echo "  FAIL: malformed JSON -> $code"; exit 1; }

echo "docker: the image definition is coherent"
grep -q 'HEALTHCHECK' Dockerfile
grep -q 'printlab ping' Dockerfile
grep -q 'USER printlab' Dockerfile
grep -q 'include_str' crates/pl-web/src/lib.rs
if command -v docker >/dev/null 2>&1; then
    PRINTLAB_LLM_BASE_URL=http://x/v1 PRINTLAB_MODEL=m docker compose config -q \
        && echo "  docker compose config: valid"
else
    echo "  (docker not installed here: Dockerfile/compose checked by grep only)"
fi

echo "ok"
