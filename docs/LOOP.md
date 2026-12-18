# The experiment loop protocol

Mechanical rules that make results trustworthy. `pl-loop` enforces the ones marked
**(guard)**; the rest are conventions the reasoner prompt must restate.

## 0. Session start

1. Print/verify the **control artifact** and update the baseline. If any control
   measurement is outside its control limits, **stop** — the instrument drifted
   (camera, exposure, filament, nozzle wear), and any finding today is suspect.
2. Record nuisance state: filament material/brand/spool-id, hours since dried,
   chamber RH and temp if sensed, nozzle diameter + hours used.

**(guard)** A session with a failed control may not create accepted changes.

## 1. Localize before hypothesizing

Order matters. Do not ask "what's wrong with this print"; ask "what is at this
location". Required before any hypothesis:

- defect Z (from layer-band analysis) → layer index → G-code byte range
- defect XY → the feature that lives there → the *move class* that drew it
  (external perimeter / internal perimeter / top skin / infill / travel / bridge)

## 2. Hypothesize

Given (symptom vector, feature JSON, causal graph), produce a ranked list of
`Fault` with `p`, and for each: the parameter, direction, and a **prediction**
expressed in measurement units. A hypothesis with no predicted number is not a
hypothesis.

Rank by expected information gain, not by probability:

```
score(test) = Σ_hypotheses  p(h) · |E[measurement | h] − E[measurement | ¬h]|
```

Pick the test that maximizes *separation*, i.e. the one where the top two
hypotheses disagree the most. A likely-but-non-discriminating hypothesis
postpones its test; a less likely one that would rule out half the field goes first.

## 3. Run it

**(guard)** Exactly one variable differs from the immediately preceding accepted
state. `pl_ledger::Ledger::append` refuses otherwise.

- Prefer a runtime-only change (`SET_PRESSURE_ADVANCE`, `SET_RETRACTION`,
  `SET_VELOCITY_LIMIT`, `M106`, `M104`) so the G-code file is identical and no
  slicer nondeterminism enters. Re-slicing is required only for geometry, line
  width, perimeters, seams, and baked speeds.
- Prefer a **swept artifact** (`pl-patterns`) over an A/B: one print, N points on
  the curve, and the curve beats the point.
- Reset globals to baseline between sweep regions; randomize or interleave region
  order if thermal drift is plausible across a >10 min artifact.
- Snapshot at layer 1 and abort early on failure (see `examples/klipper/`).

## 4. Measure and decide

- Re-measure the **same metric** the hypothesis predicted. New metrics for new
  hypotheses; don't grade a PA experiment on stringing.
- Accept iff `improvement > threshold` **and** `improvement > 2·combined
  uncertainty`, pre-registered in the ledger entry before printing. A
  "looks better" is not an accept.
- On accept, write the new value into the tuning file (never hand-edit
  `printer.cfg`) and re-run the control artifact.
- On reject, keep the negative result in the ledger. Negative results are what
  stop the loop from re-testing the same dead end in six weeks.

## 5. Fit, don't nudge

With ≥3 points on a dose-response curve, fit `measurement = f(param)` (start with
`calibrate` / Levenberg-Marquardt, or even a local linear fit near the optimum)
and **invert** it for the target measurement. Report the fit residual: if the
inverted value sits outside the swept range, the sweep range was wrong and that
is itself the finding.

## 6. Budget

Each iteration costs filament, time, and wear. Enforce:

- `max_print_minutes_per_experiment` (sweeps are why this can stay small)
- `max_iterations` per session, then escalate to a human with the ranked
  open questions and the next-best discriminating tests
- never auto-commit a change to `printer.cfg` for a parameter that has not been
  validated on a *real* part after being tuned on a *calibration* artifact —
  calibration artifacts overfit

## Cost model, to sanity-check the ranking

| Artifact | Minutes | What it measures |
|---|---|---|
| Single-extrusion line-width strip | ~3 | flow, line width, temp/width slope |
| 4-region PA corner grid | ~8 | PA, `square_corner_velocity`, accel |
| Retraction × travel-speed grid | ~10 | strings, blobs |
| First-layer-only on a 60 mm square | ~2 | `z_offset`, adhesion, bed mesh |
| Control cube | ~15 | everything, drift detection |

The point of the sweep-in-one-print design is that a full dose-response curve
costs about as much as one A/B test with a re-slice.
