# printlab — a closed-loop debugger for Klipper prints

Status: design + compiling skeleton. Nothing here is magic; the value is in the
split between the parts.

---

## 1. The problem with "photo + gcode + LLM"

Asking one model call to debug a print asks it to do four separate jobs:

| # | Job | LLM suitability |
|---|-----|-----------------|
| 1 | **Localize** — where (x, y, z, layer) did this happen | Terrible. No pixels, no units. |
| 2 | **Classify** — which fault family is this | OK, given measurements |
| 3 | **Attribute** — which mechanism caused it | Good, given a causal graph |
| 4 | **Decide** — which parameter, which direction, how much | Good, given a dose-response curve |

The pipeline fails at 1, and everything downstream inherits that. Handing a model
a 30 MB G-code file does not help: it cannot associate a bulge on the left wall
with the perimeter chain at layer 214, so it guesses, and the guess is plausible
in both directions. That is the whole reason it "works sometimes."

**Principle: the LLM is the scientist, not the microscope.** Deterministic code
senses; the model hypothesizes, chooses experiments, and explains.

## 2. Three layers

### Layer A — deterministic perception (`pl-measure`)

Every photo becomes numbers in physical units before anything reasons about it.

- **Pixel→mm**: one-time calibration from a printed ArUco/AprilTag/ChArUco target
  fixed to the bed. Gives a homography per camera mount, plus a per-session
  exposure/white-balance normalization against the target's known patches.
- **Localizers**: the side view of a part contains a vertical periodicity whose
  frequency *is* the layer height and whose phase discontinuities *are* layer
  shifts. A band-profile cross-correlation gives the Z of the defect.
- **Residual images**: rasterize the G-code into expected top and side views,
  align, subtract. The difference map is the localizer, and it yields a layer
  index that can be mapped back to exact G-code line numbers. This single step
  converts an unbounded question into "here are the 40 lines that drew this."

See [`MEASUREMENT.md`](MEASUREMENT.md) for the fault → detector → parameter map.
Each detector must return a number with an uncertainty, never a verdict.

### Layer B — G-code as features, not as text (`pl-gcode`)

Do not send the file. Send a few kilobytes of derived quantities, in physical
units. The highest-value one, because it is deterministic and invisible to a
vision model:

> **Volumetric flow per move.** `mm³/s = (ΔE × π·(d/2)²) / move_time`. Compare it
> against the hotend's melt-power ceiling at the *printed* temperature. A large
> class of "mystery under-extrusion / poor layer bonding / inconsistent walls" is
> simply a requested flow the heater cannot melt, and no amount of looking at the
> artifact will tell you that.

Reference implementation: `pl_gcode::flow` (working, tested), with the whole
program reduced to a `features.json` by `pl_gcode::features`.

Also extracted per layer and per feature-type: speeds, accelerations (Klipper
`VELOCITY`/`ACCEL`, `JERK`→`square_corner_velocity`), retraction events vs.
travel-length distribution, minimum feature size vs. nominal line width,
thin-wall regions, unsupported bridge spans, overhang angles, fan schedule,
temperature changes, and where `pressure_advance` is set.

When raw G-code is genuinely needed, the feature JSON carries byte offsets, so
the controller can quote the ±40 lines around the localized layer.

### Layer C — the LLM as controller (`pl-loop`)

Inputs: symptom vector (numbers), feature JSON, the causal graph, the ledger of
past experiments. Output is *always* structured:

```json
{"cause":"under_extrusion","confidence":0.62,
 "test":"line_width_sweep","param":"flow","range":[0.94,1.06],
 "prediction":"line width 0.42mm ±0.02 if flow is the cause, 0.48 if PA is"}
```

The model's job is to pick the **discriminating** experiment — the test whose
outcome the competing hypotheses disagree about — not to run all of them. If you
only implement one idea from this document, implement that ranking step; it is
what turns "print 6 candidates and eyeball them" into "print 1 and know".

The model should also be allowed to *write* new test patterns (Layer C →
`pl-patterns`) and to read your printer's docs, which is where it is strongest.

## 3. The loop

```
snapshot ─▶ measure ─▶ localize ─▶ hypothesize ─▶ rank discriminating tests
                                                              │
   accept change ◀── regress dose-response ◀── print ◀────────┘
        │                                     (one variable at a time)
        └─▶ write to ledger; keep or revert; go round again
```

Two properties make this cheap enough to actually run:

**Sweep inside one print.** Do not re-slice per test case. `pl-patterns` generates
a G-code artifact with N regions, each laid down at a different parameter value,
using Klipper *runtime* commands so a single file explores the whole curve:
`SET_PRESSURE_ADVANCE`, `SET_RETRACTION`, `SET_VELOCITY_LIMIT
ACCEL=/VELOCITY=/SQUARE_CORNER_VELOCITY=`, `M106`, `M104`.

**Fit the parameter, don't nudge it.** Once you have a dose-response curve
(measurement vs. parameter value), you can *invert* it: measure corner radius →
`PA = 0.32`. "Try 10% less" is what a human without a curve does. The reference
`pl_patterns::LineWidthStrip` and `pl_patterns::gcode` produce exactly such a
print today, and `printlab sweep line-width` writes one out.

Guardrails, enforced by `pl-loop`:

- Exactly one variable differs between a baseline print and a test print.
- Hash `printer.cfg` + slicer profile + filament spool into every ledger entry;
  refuse to compare two experiments whose hashes differ outside the intended
  variable.
- A change is accepted only if the measurement improves past a pre-registered
  threshold, not because the photo "looks better".

## 4. The missing piece: an eval corpus

The reason the current approach feels random is that nothing measures it. Build
the ground-truth set first, deliberately:

For each of ~12 parameters, print the standard artifact set with that parameter
wrong by ±50%, ±25%, ±10% and nominal. Each print stores images + feature JSON +
**the true cause and the true magnitude**, because you set them. Cost: a few
dozen hours of unattended printing. Payoff:

1. You can report top-k accuracy for the whole pipeline and iterate on it.
2. You get the dose-response curves for free, which is what Layer 3 fitting needs.
3. A boring gradient-boosted model over your numeric features will likely beat
   the VLM, offline, at zero cost per call. Keep the VLM for the faults nobody
   thought to write a detector for, and for choosing experiments.
4. You learn which symptoms are genuinely non-identifiable — and therefore which
   discriminating test is mandatory. (Under-extrusion and over-extrusion both
   surface as "bad top surface"; only a line-width measurement separates them.)

Also log **nuisance variables**: material, hours since dried, chamber RH, ambient.
A defect that refuses to reproduce across identical settings is usually wet
filament, and no amount of clever diagnosis will find it in a photo.

Run one **control print** of a known-good artifact every session and
control-chart its measurements, so camera/exposure/filament drift shows up as a
baseline shift rather than as a false finding.

## 5. Failure detection during the print

Highest immediate ROI, and independent of everything above. `delayed_gcode` +
Moonraker snapshots at the first ~10 layers and after long pauses; a cheap check
(silhouette vs. expected footprint from the rasterizer, mean brightness on the
bed outside the part) aborts a doomed print at layer 5 instead of hour 5. See
`examples/klipper/`.

## 6. Crate map

| Crate | Layer | Contents |
|-------|-------|----------|
| `pl-gcode` | B | Tokenizer, feature extraction, **volumetric-flow analysis (works today)** |
| `pl-measure` | A | `PhysicalMeasure` trait, `Scale` (px→mm), `Frame`/`View`, `profile::ColumnProfile` localizer, `MockMeasure` |
| `pl-patterns` | A/C | G-code artifact generators; `LineWidthStrip` and `CornerGrid` emit real G-code today |
| `pl-moonraker` | – | Typed JSON-RPC `Request` builders, `Tunable` (the runtime knobs), injected `Transport` |
| `pl-ledger` | – | JSONL records, pre-registered predictions, one-variable guard over caller-supplied `sha256` context hashes |
| `pl-causal` | C | `graph()` fault table, `Hypothesis`/`Test`, `separation`, `rank_tests` |
| `pl-loop` | C | Pure `Controller::step` state machine + the `Reasoner` seam; `ScriptedReasoner` ships, the LLM impl does not yet |
| `printlab` | – | CLI: `features`, `sweep`, `ledger`, `plan` |

Deliberate dependency note: `pl-measure` holds **no** OpenCV. Vision backends are
heavy and opinionated; they implement the `PhysicalMeasure` trait in a separate
`pl-measure-opencv` crate so the core stays `cargo check`-able in a second and
testable without a camera.

## 7. Build order

1. `pl_gcode::flow` feature JSON (no hardware). Find real bugs on old prints today.
2. ~~Pixel→mm + line-width/flow reader. First closed number.~~ **Reordered:** the
   front door went first — `pl-orca` + `pl-llm` + `pl-diagnose` + `pl-web`, a
   single-shot diagnosis from a photo and the real file
   ([`SERVICE.md`](SERVICE.md)). It ships constrained and sampled rather than
   open-ended, and every run appends a labelled-in-waiting line to
   `data/diagnoses.jsonl`.
3. Pixel→mm + line-width/flow reader. Still the missing number: without it the
   pipeline reasons about what the file asked for, not what the print achieved.
4. Fault-injection corpus generation + ledger. Now you have a metric — and step 2
   is what generates its input cheaply.
5. Pattern generators + `pl-loop` with the discriminating-test ranker. The ranker
   exists and is used by the service; wiring a `recommended_tests` answer back
   into a printed artifact is the remaining hand-off.
6. Residual-image localizer (rasterize gcode, subtract).
7. VLM as fallback labeler for unmeasured faults, and as test author.

## 8. Known traps

- **Non-identifiability.** Many causes, one symptom. The design must be able to
  answer "I cannot tell A from B without test T", and rank T highly, rather than
  emitting a confident wrong cause.
- **Consistency, not accuracy, is the VLM failure mode.** Sample the verdict 5×
  at temperature > 0, take the majority, and use disagreement as the uncertainty
  estimate. If the 5 samples disagree, you need more measurement, not a better prompt.
- **Colour dependence.** Grey PETG and black PLA break naive thresholding.
  Work in HSV, normalize against the calibration target in-frame, and print all
  calibration artifacts in one filament for the whole corpus.
- **Lighting is part of your instrument.** Fixed diffuse enclosure, fixed
  exposure, no auto-ISO. Otherwise you are measuring the sun.
- **`SET_VELOCITY_LIMIT` and speed factor are global.** Reset them between sweep
  regions or your "baseline" region is contaminated by the last test region.
- **Don't trust retraction G-code as truth.** Slicers emit `G11`/`G10` or
  firmware strings (`;RETRACT` comments) differently per slicer and per version.
  Parse what actually reached the toolhead.
