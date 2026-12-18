# printlab

A closed-loop debugger for Klipper prints: **measure** the artifact, **localize**
the defect, **hypothesize** a cause, **print the test** that best separates the
candidates, **fit** the parameter, repeat.

The premise, stated once:

> **The model is the scientist, not the microscope.**

Asking an LLM to debug a print from a photo and a 30 MB G-code file asks it to
localize, classify, attribute, and decide in one shot — with no units, no
repeatability, and no way to be wrong. It works sometimes because it is good at
two of those four jobs. This splits them: deterministic code turns images into
millimetres and G-code into physical quantities, and the model only ever reasons
over numbers.

Read [`docs/DESIGN.md`](docs/DESIGN.md) first. Then
[`docs/MEASUREMENT.md`](docs/MEASUREMENT.md) for what to measure,
[`docs/LOOP.md`](docs/LOOP.md) for the protocol, and
[`docs/DATA.md`](docs/DATA.md) for the schemas.

## Try the parts that already work

```sh
cargo run --bin printlab -- features examples/patterns/corner_grid.gcode --flow-ceiling 8
cargo run --bin printlab -- sweep line-width --out /tmp/strip.gcode
cargo run --bin printlab -- plan
cargo test --workspace
```

- **`features`** parses G-code and reports mm³/s per move against a melt ceiling,
  layer statistics, retractions, and the byte offset of the worst line. This finds
  real bugs today and needs no hardware. `examples/patterns/features.sample.json`
  is its output for the shipped sweep.
- **`sweep`** generates an artifact that sweeps one parameter *within one print* —
  a flow-multiplier ladder by scaling `E`, and a `SET_PRESSURE_ADVANCE` ladder by
  runtime command, so no re-slice and no second uncontrolled variable.
- **`plan`** runs the controller over a worked example, with no printer, camera,
  or API key, and prints the action trace:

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
guard refusing to print anyway.

## Layout

| Crate | Role |
|---|---|
| [`pl-gcode`](crates/pl-gcode) | G-code → physical quantities. **Working.** |
| [`pl-measure`](crates/pl-measure) | Images → millimetres. Traits, `Scale`, and a tested side-profile localizer; no vision backend on purpose. |
| [`pl-patterns`](crates/pl-patterns) | Sweep-in-one-print artifact generators. **Working.** |
| [`pl-moonraker`](crates/pl-moonraker) | Typed JSON-RPC builders + `Tunable`, the runtime knobs. Transport injected. |
| [`pl-causal`](crates/pl-causal) | Fault graph and discriminating-test ranking. **Working.** |
| [`pl-ledger`](crates/pl-ledger) | Pre-registered predictions, and the one-variable guard. **Working.** |
| [`pl-loop`](crates/pl-loop) | Pure state machine + the `Reasoner` seam. **Working.** |
| [`printlab`](crates/printlab) | CLI. |

## Not built yet

Honest list, because these are where the work is:

- `pl-measure-opencv`: ArUco pixel→mm, corner radius, string mass, blob count.
  Implements `PhysicalMeasure`; nothing above it changes when it lands.
- A G-code rasterizer for residual images (expected vs. actual → the layer index).
- A `Reasoner` implementation, and the `samples: 5` self-consistency it needs.
- The fault-injection corpus. Until it exists nothing here has a measured
  accuracy, which is the exact complaint that motivated the project.
- Ledger write-back of accepted values into a tuning file, with the
  real-part-validation gate.

`scripts/smoke.sh` runs the three checks. `examples/klipper/printlab.cfg` is the
printer side: first-layer watch plus the runtime tune macros.

## Ground rules

Written down because violating them is how a system like this quietly produces
confident nonsense:

1. One variable per experiment. `Ledger::append` refuses otherwise.
2. Predict the number **before** printing. No prediction, no measurement recorded.
3. Accept only on `improvement > threshold` **and** `> 2·combined uncertainty`.
   "Looks better" is not evidence.
4. A failed control artifact stops the session. The instrument drifted; today's
   findings are not real.
5. Log the spool and its dryness. Faults that refuse to reproduce are usually
   wet filament, and no camera will ever tell you that.
6. Calibrate on a sweep, confirm on a real part. Calibration artifacts overfit.
