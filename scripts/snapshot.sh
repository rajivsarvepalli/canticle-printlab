#!/usr/bin/env bash
# Capture one frame and hand it to the measurement layer.
#
# Invoked by Klipper's `RUN_SHELL_COMMAND`, so it must never block the toolhead
# for long and must never fail the print. It always exits 0. Aborting a print
# happens through Moonraker's own API, not through this process's exit code.
#
# Usage: snapshot.sh /path/to/layer-0007.jpg
set -u

TARGET="${1:?usage: snapshot.sh <output-path>}"
CAMERA_URL="${CAMERA_URL:-http://cam.local:8080/?action=snapshot}"
MOONRAKER_URL="${MOONRAKER_URL:-http://localhost:7125}"
LEDGER_DIR="${LEDGER_DIR:-/home/pi/printlab/data/live}"

mkdir -p "$LEDGER_DIR"

# --max-time is not optional: a camera that has wedged must cost us one frame,
# not the print.
curl -fsS --max-time 8 -o "$TARGET" "$CAMERA_URL" || exit 0

# Plug-in point. This is `pl_measure::PhysicalMeasure::measure` behind a CLI, and
# until that crate has a vision backend there is nothing to call: frames are
# collected so the corpus exists the day the detector lands.
#
#   verdict=$(printlab measure "$TARGET" --detector first_layer_silhouette@1 \
#              --calibration /home/pi/printlab/data/calibration/bed-cam-1.json)
#   if [ "$(printf '%s' "$verdict" | jq -r '.fail')" = "true" ]; then
#       curl -fsS -X POST "$MOONRAKER_URL/printer/print/cancel" >/dev/null
#       printf 'printlab: aborted at %s\n' "$TARGET" >> "$LEDGER_DIR/aborts.log"
#   fi

exit 0
