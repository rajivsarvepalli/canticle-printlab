# Data schemas

Experiments are append-only JSON Lines, so a year of them stays `grep`-able and
diff-able, and a crashed run never leaves a half-written database.

Reports are the exception. They are looked up, searched, filtered and deleted,
which are the things an append-only file cannot do, so they are kept in SQLite
([below](#diagnosesdb--the-reports)) and exported as JSON Lines when a file is
what is wanted.

## `ledger.jsonl` — one experiment per line

```json
{
  "id": "exp-2026-12-18-003",
  "session": "ses-2026-12-18-a",
  "hypothesis": {
    "fault": "under_extrusion",
    "cause": "flow_ceiling_exceeded",
    "param": "flow",
    "direction": "decrease",
    "prediction": { "metric": "line_width_mm", "value": 0.42, "uncertainty": 0.02 }
  },
  "change": { "param": "flow", "from": 1.00, "to": 0.94 },
  "baseline_exp": "exp-2026-12-18-002",
  "artifact": { "name": "line_width_sweep", "gcode_sha256": "…", "minutes": 3.1 },
  "context": {
    "printer_cfg_sha256": "…",
    "slicer_profile_sha256": "…",
    "filament": { "material": "PETG", "brand": "…", "color": "grey",
                  "spool_id": "…", "hours_since_dried": 42 },
    "ambient": { "chamber_c": 22.5, "humidity_pct": 38 },
    "nozzle_hours": 180
  },
  "measurements": [
    { "metric": "line_width_mm", "value": 0.443, "uncertainty": 0.008,
      "z_mm": 0.2, "detector": "linewidth_strip@1" }
  ],
  "decision": { "accepted": false, "threshold": 0.02, "delta": 0.007 },
  "images": ["2026-12-18/exp-003/top.jpg", "2026-12-18/exp-003/side.jpg"],
  "notes": "linear fit residual 4% — sweep range too narrow, re-run 0.88–1.00"
}
```

Why some of these fields exist:

- `context.*_sha256` — the one-variable guard cannot be checked without them.
- `hypothesis.prediction` — written **before** the print. This is the difference
  between an experiment and a story you tell afterwards. `pl-loop` refuses to
  record a measurement for a hypothesis with no prediction.
- `decision.threshold` — pre-registered, same reason.
- `gcode_sha256` — proves the runtime-parameter claim (same file, different
  `SET_*` commands) rather than hoping the slicer was deterministic.

## `diagnoses.db` — the reports

| Table | Column | What it is |
|---|---|---|
| `reports` | `seq` | insertion order, and the key |
| | `id` | `diag-…`, unique |
| | `at_ms` | when, milliseconds since 1970 UTC: what the list is sorted by |
| | `printer` | its name, or empty |
| | `row` | what a list shows, as JSON |
| | `search` | what a search reads, in lower case |
| `bodies` | `seq`, `body` | the whole report as JSON, the line it used to be |

`row` and `search` are worked out from `body` and can be worked out again: raise
`SCHEMA_VERSION` in `store.rs` when they change. They are a table apart from the
bodies because a search over thousands of reports then reads megabytes and not a
hundred of them. Deleted rows are overwritten (`secure_delete`) and their space is
given back (`auto_vacuum`).

## `features.json` — from `pl-gcode`, per printed file

```json
{
  "source_sha256": "…", "bounds_mm": [180, 180, 42], "layers": 210,
  "nozzle_mm": 0.4, "filament_diameter_mm": 1.75,
  "requested_max_flow_mm3_s": 21.7,
  "flow": {
    "ceiling_mm3_s": 14.0,
    "violating_moves": 1732,
    "violating_layer_range": [118, 204],
    "worst_mm3_s": 21.7,
    "worst_layer": 143,
    "worst_gcode_byte": 4011782
  },
  "layers": [ { "z": 0.2, "gcode_byte_start": 91204, "move_count": 812,
                "perimeter_mm": 940.2, "max_flow_mm3_s": 8.1, "retractions": 12 } ],
  "retraction": { "count": 2140, "median_travel_mm": 6.4,
                  "short_travels_with_retraction": 41 },
  "thin_walls": { "regions_below_2x_line_width": 3 },
  "bridges": { "max_unsupported_span_mm": 18.2 }
}
```

`worst_gcode_byte` / `gcode_byte_start` are the bridge back to Layer C: quote the
model the exact 40 lines instead of the file.

That is the target shape. What `printlab features FILE` emits today is
`pl_gcode::features::Features`: layers, filament, the flow verdict with its byte
offset, per-feature speed and flow, trips (and trips between parts), how each
was retracted, gap-fill pieces, solid lines with nothing under them, bridge
spans, wall crossings and runtime overrides are in it. Bounds, thin walls and a
source hash are not yet. On stderr it also says whether its layer count and
filament length match the totals the slicer wrote into the file.

## `calibration.json` — per camera mount, not per session

```json
{
  "camera": "bed-cam-1", "mounted": "2026-11-02",
  "intrinsics": { "fx": 902.4, "fy": 903.1, "cx": 641.2, "cy": 480.8,
                  "distortion": [-0.31, 0.09, 0.001, -0.002] },
  "homography_bed_to_px": [[…], […], [1.0, 1.0, 1.0]],
  "px_per_mm_at_bed": 3.91,
  "reference_patch_rgb": [[…]],
  "verified_against_control": { "date": "2026-12-17", "max_error_pct": 0.4 }
}
```

A measurement without a valid, recently verified `calibration.json` is
`uncertainty = ∞` and must not be used to accept a change.

## Control-chart record

```json
{ "session": "ses-2026-12-18-a", "control": "cube-v1",
  "values": { "line_width_mm": 0.401, "corner_radius_mm": 0.42, "mass_g": 6.21 },
  "limits_violated": [] }
```

## Naming

```
data/
  calibration/<camera>.json
  sessions/<session-id>/<exp-id>/{top.jpg,side.jpg,features.json,gcode.sha256}
  ledger/ledger.jsonl
  diagnoses.db
  <report-id>/{1-top.jpg,2-side.jpg}     with web.save_images, deleted with the report
  control/chart.jsonl
```

Raw artifacts are never rewritten; a report its owner deletes is gone. Re-running a detector emits a new measurement
record with the detector version in its id (`linewidth_strip@1`), so an old
conclusion can always be recomputed rather than trusted.
