# printlab

A closed-loop debugger for Klipper prints, with a working front door:
**give it a printer, the G-code that failed, and a few photos — get back the
OrcaSlicer settings to change, in the order to try them.**

```sh
cp .env.example .env          # printer URLs, model endpoint, model id
docker compose up -d --build  # or start it empty and finish in the browser
open http://localhost:8130
```

The web service runs on any host that can see your printers; the model can live
somewhere else entirely (any OpenAI-compatible **Responses API** — llama.cpp,
Ollama, LM Studio, vLLM, or a gateway — with a base URL and an optional API key).
Multiple printers, mobile-friendly. And once it is up, the **console in the
browser** configures both: model endpoint, key, and the printer fleet, each with a
*test connection* button, saved to `data/settings.json` and applied without a
restart. The config file and environment still work and win on a fresh container —
the page tells you where every value came from, and reset falls back.
[`docs/SERVICE.md`](docs/SERVICE.md) is the deployment and API reference.

The premise, unchanged, still governs everything:

> **The model is the scientist, not the microscope.**

Asking an LLM to debug a print from a photo and a 30 MB G-code file asks it to
localize, classify, attribute, and decide in one shot — with no units, no
repeatability, and no way to be wrong. It works sometimes because it is good at
two of those four jobs. This splits them: deterministic code turns a G-code file
into physical quantities and constrains the answer to settings that exist, and
the model only ever reasons over numbers plus a picture.

Read [`docs/DESIGN.md`](docs/DESIGN.md) for the reasoning,
[`docs/SERVICE.md`](docs/SERVICE.md) for the service,
[`docs/MEASUREMENT.md`](docs/MEASUREMENT.md) for what to measure,
[`docs/LOOP.md`](docs/LOOP.md) for the protocol, and
[`docs/DATA.md`](docs/DATA.md) for the schemas.

## What you get back

Pick a printer from a searchable dropdown, pick the print from its history (the
last five, searchable, "load more") or any file in `gcodes/`, drop photos, add what
you noticed. The job you picked is part of the evidence: status, how long it ran,
and Klipper's own failure text — which outranks an interpretation of a photograph.

```jsonc
// POST /api/diagnose → 200 OK   (keys asserted by crates/pl-web/tests/api.rs)
{
  "id": "diag-20261221T183012Z-004",
  "diagnosis": {
    "summary": "Flow is 34% above the measured melt ceiling on the outer walls…\n[2 of 3 samples named under_extrusion first; the rest named over_extrusion (1)]",
    "causes": [
      { "fault": "under_extrusion", "param": "filament_max_volumetric_speed",
        "confidence": 0.7, "metric": "line_width_mm", "prediction": 0.33,
        "evidence": "max_observed 28.4 mm³/s vs ceiling 21.0 at layer 214" }
    ],
    "changes": [{
      "key": "filament_max_volumetric_speed", "label": "Max volumetric speed",
      "path": "Prepare > Filament > Settings > Max volumetric speed",
      "value": 18.0, "unit": "mm³/s", "direction": "down",
      "support": 2, "confidence": 0.68,
      "runtime_script": null
    }],
    "rejected": [{ "setting": "intermediate_layer_retract",
                   "reason": "not an OrcaSlicer setting in the catalog" }],
    "cannot_tell_apart": ["under_extrusion vs over_extrusion"],
    "measurements_needed": ["line width at the outer wall, mm"],
    "agreement": { "requested": 3, "usable": 3, "primary": "under_extrusion",
                   "votes": 2, "fraction": 0.66,
                   "per_sample": ["under_extrusion", "under_extrusion", "over_extrusion"] }
  },
  "recommended_tests": [{ "id": "line_width_strip@1", "metric": "line_width_mm",
    "minutes": 3.0, "separates": ["under_extrusion", "over_extrusion"],
    "why": "the causes disagree about line_width_mm by 0.140, which one 3-minute print settles",
    "generate": "printlab sweep line-width --out line_width_strip@1.gcode" }],
  "evidence": { "file": { "layers": 214, "flow": { "max_observed_mm3_s": 28.4 } },
                "state": { "config": { "extruder": { "pressure_advance": 0.04 } } },
                "image_count": 2 },
  "warnings": ["the melt ceiling for voron is assumed, not measured: the flow verdict is provisional"]
}
```

The `POST /api/diagnose` response also carries `text`: the same plain-text report
`printlab diagnose` prints, so a Klipper macro can `curl` it into a notification.

## Why the answer is checkable

- **The file is never sent to the model.** `pl-gcode` parses it into <2 KB of
  physical quantities — requested volumetric flow per layer against your hotend's
  melt ceiling, retraction counts, travel distribution, runtime overrides, byte
  offsets of the worst layers. `printlab diagnose --gcode x.gcode --no-llm` prints
  exactly what would have been sent.
- **Settings must exist.** Every `changes[].setting` is resolved against
  `pl-orca`'s 56-setting catalog — real OrcaSlicer config keys, real UI paths,
  sane bounds, and the aliases models type (`flow`, `pa`, `jerk`, `wall_loops`).
  Anything else is dropped and listed as dropped, in front of you.
- **Values are clamped and quantized** to what a human can dial in, with the
  original shown when a clamp fired.
- **The verdict is sampled N times.** The spread is reported as the answer's error
  bar. Three samples naming three faults is a *finding* about the evidence, not a
  prompt bug — and it is what promotes the discriminating test to the top of the
  report.
- **Every cause must predict a number**, so `pl-causal` can rank *which print
  separates them* by `separation × coverage / minutes`:

```text
0 PrintControl { artifact: "control_cube@1" }
1 Measure { artifact: "artifact@1" }
2 RequestHypotheses { measurements: ["line_width_mm=0.330±0.008@linewidth_strip@1"] }
3 RunTest { test: "line_width_strip@1", separates: [under_extrusion, over_extrusion] }
4 Measure { artifact: "line_width_strip@1" }
5 RequestHypotheses { measurements: ["line_width_mm=0.330"] }
6 Escalate { questions: ["budget exhausted: full_part_reprint@1 needs 95 min, 60 left"] }
```

Step 3 is the whole idea: both available tests measure line width, one costs three
minutes and one costs ninety-five, and the ranking picks the cheap one *because
the two leading hypotheses disagree about it by 0.14 mm*. Step 6 is the budget
guard refusing to print anyway. `printlab plan` reproduces that trace with no
printer, no camera, and no API key.

## Try the parts

```sh
cargo run --bin printlab -- serve                      # the website + console
cargo run --bin printlab -- doctor                     # can I reach anything?
cargo run --bin printlab -- diagnose --gcode f.gcode --image a.jpg --printer voron
cargo run --bin printlab -- diagnose --gcode f.gcode --no-llm   # evidence only
cargo run --bin printlab -- orca --key flow            # resolve a setting name
cargo run --bin printlab -- features examples/patterns/corner_grid.gcode --flow-ceiling 8
cargo run --bin printlab -- sweep line-width --out /tmp/strip.gcode
cargo run --bin printlab -- plan
cargo test --workspace                                 # 198 tests, no hardware
./scripts/smoke.sh
```

## Layout

| Crate | Layer | Role |
|---|---|---|
| [`pl-web`](crates/pl-web) | C | axum API + the embedded page. **Working.** |
| [`pl-diagnose`](crates/pl-diagnose) | C | evidence → prompt → N samples → validated Orca changes. **Working.** |
| [`pl-llm`](crates/pl-llm) | C | Responses API client, defensive JSON extraction, sampling. **Working.** |
| [`pl-orca`](crates/pl-orca) | – | the OrcaSlicer vocabulary the model may name, with bounds and Klipper equivalents. **Working.** |
| [`pl-printers`](crates/pl-printers) | – | Moonraker over HTTP for N printers: list, download, live config. **Working.** |
| [`pl-config`](crates/pl-config) | – | one config file + environment overrides; secrets stay in env. **Working.** |
| [`pl-gcode`](crates/pl-gcode) | B | G-code → physical quantities. **Working.** |
| [`pl-patterns`](crates/pl-patterns) | A/C | sweep-in-one-print artifact generators. **Working.** |
| [`pl-causal`](crates/pl-causal) | C | fault graph and discriminating-test ranking. **Working.** |
| [`pl-ledger`](crates/pl-ledger) | – | pre-registered predictions, and the one-variable guard. **Working.** |
| [`pl-loop`](crates/pl-loop) | C | pure state machine + the `Reasoner` seam. **Working.** |
| [`pl-measure`](crates/pl-measure) | A | traits, `Scale`, and a tested side-profile localizer; no vision backend on purpose. |
| `printlab` | – | the CLI: `serve`, `diagnose`, `doctor`, `ping`, `orca`, `features`, `sweep`, `plan`, `ledger`, `check`. |

## Not built yet

Honest list, because these are where the work is:

- `pl-measure-opencv`: ArUco pixel→mm, corner radius, string mass, blob count.
  Implements `PhysicalMeasure`; nothing above it changes when it lands. Until
  then the service reasons about what the file *asked for*, not what the print
  *achieved* — which is why `measurements_needed` is the most important box in
  the report.
- A G-code rasterizer for residual images (expected vs. actual → the layer index).
- The fault-injection corpus. Every diagnosis is already appended to
  `data/diagnoses.jsonl` as one labelled-ready JSON line; a few dozen runs where
  you know the true cause turns this into a measured accuracy.
- Feeding `recommended_tests` back into `pl-loop`: the report tells you which
  artifact to print (`printlab sweep line-width`) and which runtime lines to send;
  the closed loop still has to be driven by hand.
- Ledger write-back of accepted values into a tuning file, with the
  real-part-validation gate.

`scripts/smoke.sh` runs the gates. `examples/klipper/printlab.cfg` is the printer
side: first-layer watch plus the runtime tune macros.

## Ground rules

Written down because violating them is how a system like this quietly produces
confident nonsense:

1. One variable per experiment. `Ledger::append` refuses otherwise.
2. Predict the number **before** printing. No prediction, no measurement recorded.
3. Accept only on `improvement > threshold` **and** `> 2·combined uncertainty`.
   "Looks better" is not evidence.
4. A failed control artifact stops the session. The instrument drifted; today's
   findings are not real.
5. Log the spool and its dryness. Faults that refuse to reproduce are usually wet
   filament, and no camera will ever tell you that.
6. Calibrate on a sweep, confirm on a real part. Calibration artifacts overfit.
7. Never let a model name a setting it was not given. Unvalidated names are
   dropped and reported, not trusted.
8. No authentication on the web service, by design: it belongs on your LAN. If it
   must be reachable from further away, put a proxy with auth in front of it.
