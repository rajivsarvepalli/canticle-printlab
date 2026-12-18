# Fault → detector → parameter map

Every row must produce a **number with units and an uncertainty**, not a verdict.
`PhysicalMeasure::measure` returns `Vec<Measurement>`, where
`Measurement { metric, value, uncertainty, z_mm, detector }` carries the Z it was
taken at and the versioned detector id that produced it.

Priority column: **P1** = build first, cheap and decisive.

## Dimensional / geometric

| Symptom family | Detector (objective) | Units | Candidate parameters | P |
|---|---|---|---|---|
| Parts don't fit | Nominal-vs-actual per feature: homography-corrected caliper on known holes/pins vs. STL dims | mm | flow, expansion compensation, `jerk`/`square_corner_velocity`, thermal shrink | P1 |
| Holes too small | Same, restricted to circular features: fit circle to hole rim | mm, bias % | PA, accel, flow, linear advance of perimeter | P1 |
| Elephant foot | Width of layer 1 overhang vs. mean width of layers 5–15 | mm | `z_offset`, first-layer flow, bed temp, nozzle temp | P1 |
| Curling / warped corners | Silhouette height at corner vs. centre, or shadow-line deviation from bed plane | mm | bed temp, fan on first layers, enclosure, brim | P2 |
| Dimensional drift with height | Same caliper measurement binned by Z | mm/mm | flow, temp drift, ambient, belt tension | P3 |

## Surface / extrusion

| Symptom family | Detector | Units | Candidate parameters | P |
|---|---|---|---|---|
| Under-extrusion (gaps, weak layers) | **Line width on a single-extrusion strip**, and top-surface inter-line gap area | mm, % area | **flow ceiling exceeded (see `pl_gcode::flow`)**, nozzle temp, partial clog, PTFE slip, idler tension | P1 |
| Over-extrusion (ridges, bulging seams) | Line width > nominal; perimeter overlap ridge height in side view | mm | flow, PA too high, temp too high | P1 |
| Corner overshoot / pinch-in | Corner radius on a top-down square, binned by the corner's approach velocity | mm vs. mm/s | `pressure_advance`, accel, `square_corner_velocity` | P1 |
| Ringing / ghosting | FFT amplitude of edge-intensity profile perpendicular to a corner; peak frequency + decay length | px→mm, Hz | input shaper type/freq (→ `SHAPER_CALIBRATE`), accel | P2 |
| Z banding / layer-height error | Vertical FFT of side profile; peak at exactly 1/layer_height = regular, sub-harmonic = belt/screw/lead-screw wobble | mm, periodicity | z alignment, leadscrew, eccentric cone, `z_tilt`, accel_to_decel | P2 |
| Blobbing / zits on top | Blob count × mean area on a flat top surface | count, mm² | retraction distance/speed, coast, wipe, travel speed, temp, **filament moisture** | P1 |
| Stringing between towers | Backlit image: total connected pixel mass of filaments crossing known travel gaps | mm² | retraction, travel z-hop, wipe, temp, cooling on travel | P1 |
| Ooze droplets on travel paths | Blob detection restricted to regions the G-code marks as travel-only | count | retraction, coast, temp | P2 |
| Layer shifting | Cross-correlation offset between adjacent layer bands, as a function of Z | mm | `square_corner_velocity`, accel, belt tension, A4988/TMC current, stealthThreshold, skew, collisions | P2 |
| Vomit / seam blowout | Local area of high-brightness extruded blobs at perimeter seams | mm² | seam placement, PA, pressure equalization, coast | P2 |

## First layer (print or fail)

| Detector | Units | Parameters | P |
|---|---|---|---|
| Layer-1 footprint vs. expected rasterized footprint (IoU) | % | `z_offset`, bed temp, bed mesh, `screws_tilt`, nozzle wipe | **P0** |
| Squish: layer-1 line width vs. layer-3 line width | mm | `z_offset` | **P0** |
| Release/curl at corner during print (mid-print snapshot) | mm | adhesion, brim, draft | P1 |

`z_offset` is the single most common cause of a failed print and it is the
easiest to measure objectively, which is why it is P0.

## Non-identifiability notes

Pairs that a photo alone cannot separate; the controller must treat these as
requiring a discriminating test:

- under-extrusion ⟷ partial clog ⟷ flow ceiling exceeded → separate by
  **line width vs. requested mm³/s** (ceiling) and by a cold-pull / purge mass check
- over-extrusion ⟷ PA too high → separate by whether the error is *in corners only*
- ringing ⟷ layer shifting → separate by whether the offset is periodic (ringing)
  or a step (shift)
- wet filament ⟷ too-hot temp ⟷ too-slow travel → separate by a **dry-vs-wet A/B**
  on the same stringing tower; no image can tell you this
- warping ⟷ bad first layer ⟷ bad bed mesh → separate by the layer-1 IoU at t=1 min
