# printlab

A closed-loop debugger for Klipper prints, with a working front door:
**give it a printer, the G-code that failed, and a few photos — get back the
OrcaSlicer settings to change, in the order to try them.**

```sh
cp .env.example .env          # printer URLs, model endpoint, model id
docker compose up -d --build  # or start it empty and finish in the browser
open http://localhost:8130
```

No printer and no model to hand? The whole thing runs on a built-in print that
failed, with nothing plugged in and nothing written:

```sh
cargo run --bin printlab -- serve --demo     # then open http://localhost:8130
```

The web service runs on any host that can see your printers; the model can live
somewhere else entirely (any OpenAI-compatible **Responses API** — llama.cpp,
Ollama, LM Studio, vLLM, or a gateway — with a base URL and an optional API key).

The page is made for the phone in your hand at the printer:

- **Three steps and one button.** Pick the print from the printer's own history,
  take photos, say what you noticed. Photos are reduced on the phone before they
  are sent, so six of them are an upload of a few megabytes, not fifty.
- **A run outlives the page.** A model takes a minute or three and a phone locks
  its screen before that. The diagnosis is a job on the server: lock the phone,
  come back, and the page picks it up again. Finished reports are kept under
  **Reports**.
- **The report is in the order you use it.** What went wrong, the one setting to
  change first with its old and new value and where to click, the checks that
  cost no print, what was ruled out, then the evidence.
- **Settings in the browser.** Model endpoint, key and printers, each with a
  *test* button, saved to `data/settings.json` and in force without a restart.
  The config file and environment still work and win on a fresh container; the
  page says where every value came from, and reset falls back.

[`docs/SERVICE.md`](docs/SERVICE.md) is the deployment and API reference, and
[`docs/DEBUGGING.md`](docs/DEBUGGING.md) is the method every report follows:
twelve rules, each shown on one real print.

The premise, unchanged, still governs everything:

> **The model is the scientist, not the microscope.**

Asking an LLM to debug a print from a photo and a 30 MB G-code file asks it to
localize, classify, attribute, and decide in one shot — with no units, no
repeatability, and no way to be wrong. It works sometimes because it is good at
two of those four jobs. This splits them: deterministic code turns a G-code file
into physical quantities and constrains the answer to settings that exist, and
the model only ever reasons over numbers plus a picture.

Read [`docs/DESIGN.md`](docs/DESIGN.md) for the reasoning,
[`docs/DEBUGGING.md`](docs/DEBUGGING.md) for the method,
[`docs/SERVICE.md`](docs/SERVICE.md) for the service,
[`docs/MEASUREMENT.md`](docs/MEASUREMENT.md) for what to measure,
[`docs/LOOP.md`](docs/LOOP.md) for the protocol, and
[`docs/DATA.md`](docs/DATA.md) for the schemas.

## What you get back

Pick a printer, pick the print from its history (the last five, with "show more"
and a search) or any file in `gcodes/`, add photos and what you noticed. The job
you picked is part of the evidence: its status, how long it ran, and Klipper's
own failure text, which outranks an interpretation of a photograph.

```jsonc
// GET /api/jobs/{id} → "report", once the job is done; POST /api/diagnose
// answers with the same thing in one request. The numbers are the demo's:
// `printlab serve --demo`. (keys asserted by crates/pl-web/tests/api.rs)
{
  "id": "diag-20261221T183012Z-004",
  "diagnosis": {
    "summary": "The print ran hot and fast for this filament, so the nozzle oozed on every trip between parts. …\n\n[2 of 3 samples named stringing first; the rest named under_extrusion (1)]",
    "causes": [
      { "fault": "stringing", "param": "nozzle_temperature", "confidence": 0.67,
        "basis": "file", "metric": "string_area_mm2", "prediction": 40.0,
        "evidence": "280 °C is the top of the profile's 240 to 280 °C range, and the nozzle makes 119 long trips between parts" }
    ],
    "changes": [{
      "key": "filament_max_volumetric_speed", "label": "Max volumetric speed",
      "path": "Filament settings > Filament > Volumetric speed limitation > Max volumetric speed",
      "how_to_open": "the edit icon beside the filament, on the Prepare tab",
      "current": "65", "current_from": "file",        // read from the file, not asked of the model
      "value": 12.0, "unit": "mm³/s", "direction": "down",
      "support": 3, "confidence": 0.7,
      "caution": null,                                 // set when the file argues against the change
      "runtime_script": null, "runtime_note": null
    }],
    "ruled_out": [{ "lever": "retraction_length", "measured": true,
                    "because": "Every one of the 119 trips between parts was retracted, by 1.2 mm at the least." }],
    "checks": [{ "action": "Purge 50 mm in the air at 280 °C: M83, then G1 E50 F300", "minutes": 2,
                 "if_so": "Popping, steam or a blistered strand means the spool is damp.",
                 "if_not": "A smooth, even strand clears moisture." }],
    "rejected": [{ "setting": "anti_ooze_mode",
                   "reason": "not an OrcaSlicer setting in the catalog" }],
    "cannot_tell_apart": ["stringing from heat vs stringing from a damp spool"],
    "measurements_needed": ["wall thickness, mm"],
    "agreement": { "requested": 3, "usable": 3, "primary": "stringing",
                   "votes": 2, "fraction": 0.67,
                   "per_sample": ["stringing", "stringing", "under_extrusion"] }
  },
  "recommended_tests": [{ "id": "retraction_tower@1", "name": "Retraction tower",
    "measures": "string area, mm²", "minutes": 12.0,
    "separates": ["stringing", "wet_filament"],
    "why": "the leading causes predict a string area 50 mm² apart, which one 12-minute print settles" }],
  "evidence": {
    "findings": [{ "id": "limit_limits_nothing", "weight": "high",
      "text": "Max volumetric speed is 65 mm³/s and the file never asks for more than 39.0: the limit limits nothing.",
      "means": "Speed alone sets the flow, so nothing holds it under what the hotend can melt.",
      "settings": ["filament_max_volumetric_speed"], "principle": "against_a_limit" }],
    "file": { "layers": 40, "flow": { "max_observed_mm3_s": 39.0, "at_feature": "gap_fill" },
              "check": { "agrees": true,                // the analyzer, held against the slicer's own totals
                         "layers": { "counted": 40.0, "slicer": 40.0, "agrees": true } } },
    "sliced_with": { "filament_type": "ASA", "nozzle_range_c": [240.0, 280.0] },
    "source": { "status": "cancelled", "print_duration_s": 1620.0 },
    "state": { "config": { "extruder": { "pressure_advance": 0.015 } } },
    "image_count": 2 },
  "warnings": ["the melt ceiling for voron is assumed, not measured: the flow verdict is provisional"]
}
```

The report also carries `text`: the same plain-text report `printlab diagnose`
prints, so a Klipper macro can `curl` it into a notification.

## Why the answer is checkable

- **The file is never sent to the model.** `pl-gcode` parses it into a few
  kilobytes of physical quantities: requested flow per feature against your
  hotend's melt ceiling, trips between parts, whether each was retracted, what
  every solid layer rests on, wall crossings, runtime overrides.
  `printlab diagnose --gcode x.gcode --no-llm` prints exactly what would have
  been sent.
- **The analyzer is checked against the slicer on every file.** The slicer
  writes its own layer count and filament length into the file. If this
  program's count does not match, that is the first line of the report, before
  any finding built on the reading.
- **What the file shows is computed, not inferred.** Each number is held against
  the limit that applies to it, in code (`pl_diagnose::findings`), and comes out
  as a sentence with the numbers in it. The model reads those first, and the page
  shows them as *measured*, apart from anything the model concluded.
- **Settings must exist.** Every `changes[].setting` is resolved against
  `pl-orca`'s 63-setting catalog: the keys OrcaSlicer 2.5 writes into a file, the
  captions and tabs its settings window is built with, sane bounds, and the
  aliases models type (`flow`, `pa`, `jerk`). Anything else is dropped and
  listed as dropped, in front of you.
- **"Now" is read from the file.** The current value of a setting comes from the
  settings block the slicer appends, not from the model's guess, and a change to
  the value a setting already has is dropped.
- **A change the file argues against is marked.** If every trip that left a
  string was already retracted in full, "more retraction" arrives with that
  sentence attached, and retraction is listed under *ruled out*.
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
cargo run --bin printlab -- serve                      # the website
cargo run --bin printlab -- serve --demo               # the same, on a built-in failed print
cargo run --bin printlab -- serve --static crates/pl-web/static   # edit the page, reload, no rebuild
cargo run --bin printlab -- doctor                     # can I reach anything?
cargo run --bin printlab -- diagnose --gcode f.gcode --image a.jpg --printer voron
cargo run --bin printlab -- diagnose --gcode f.gcode --no-llm   # evidence only
cargo run --bin printlab -- orca --key flow            # resolve a setting name
cargo run --bin printlab -- features examples/patterns/corner_grid.gcode --flow-ceiling 8
cargo run --bin printlab -- sweep line-width --out /tmp/strip.gcode
cargo run --bin printlab -- plan
cargo test --workspace                                 # 320 tests, no hardware
./scripts/smoke.sh
```

## Layout

| Crate | Layer | Role |
|---|---|---|
| [`pl-web`](crates/pl-web) | C | axum API, jobs that outlive a request, the embedded phone-first page, the demo. **Working.** |
| [`pl-diagnose`](crates/pl-diagnose) | C | evidence → findings → prompt → N samples → changes validated against the file. Holds the method. **Working.** |
| [`pl-llm`](crates/pl-llm) | C | Responses API client, defensive JSON extraction, sampling. **Working.** |
| [`pl-orca`](crates/pl-orca) | – | the OrcaSlicer vocabulary the model may name: real keys, real click paths, bounds, Klipper equivalents. **Working.** |
| [`pl-printers`](crates/pl-printers) | – | Moonraker over HTTP for N printers: list, download, live config. **Working.** |
| [`pl-config`](crates/pl-config) | – | one config file + environment overrides; secrets stay in env. **Working.** |
| [`pl-gcode`](crates/pl-gcode) | B | G-code → physical quantities, per slicer feature, checked against the slicer's own totals. **Working.** |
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
  `pl_gcode::raster` rasterizes each layer to ask what the next one rests on; it
  does not yet render an image to hold against a photo.
- Browser tests for the page. The Rust tests hold the page to its contract with
  the service (element ids, stage names, the content security policy, no parent
  selector), and `serve --demo` makes it quick to try by hand; nothing drives it
  in a browser in CI.
- The fault-injection corpus. Every diagnosis is already kept in
  `data/diagnoses.db`, and `printlab reports export` writes labelled-ready JSON lines; a few dozen runs where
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
