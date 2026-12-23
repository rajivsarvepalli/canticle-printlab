# How a print is debugged here

Twelve rules, in the order they are applied. They are the method behind every
report this service produces, and they work just as well with a pencil.

They are written down in three places that have to agree: here, in the
instructions the model is given, and on the **Method** page of the service. The
list itself lives in code (`crates/pl-diagnose/src/method.rs`), and a test fails
if this document and that list drift apart.

Each rule is here because skipping it once produced a confident wrong answer.

## The worked case

Every rule below is shown on the same print: three hollow cubes and a plug in
carbon-fibre ASA, 0.6 mm nozzle, one part in each corner of a 300 mm bed. It came
off covered in fine strings, with blobs on the walls and thick loose strands
across the tops of the cubes.

The reflex answer to a photo like that is more retraction and a lower
temperature. Following the rules got this instead:

| Setting | Was | Change to | Why |
|---|---|---|---|
| Nozzle temperature | 280 °C | 260 °C | the maker's own test temperature; the plastic runs less by itself |
| Max volumetric speed | 65 mm³/s | 12 mm³/s | 12 is 100 mm/s at this line size; 65 limited nothing |
| Spool | not known | dry, 80 °C for 4 h | rules moisture in or out |
| Part placement | one per corner | side by side | 272 trips shrink to a part width |
| Avoid crossing walls | off | on | the nozzle goes round a hole, not across it |
| Sparse infill | lightning, 15% | gyroid, 20% | puts plastic under both roofs |

And one thing ruled out: retraction length. Every long trip was already
retracted in full.

## 1. Read the numbers before the picture

Start from what can be read out of the file and the printer: temperatures,
speeds, flow in mm³/s, counts of moves. A photograph shows that something went
wrong. The numbers say what the machine was asked to do when it did.

**On the worked case.** The strings were obvious in the photo. What the file
added: the nozzle was held at 280 °C for the whole print, and walls and infill
ran at 200 mm/s, which is 22 to 24 mm³/s of plastic. Read from the G-code, not
estimated.

**In printlab.** `pl-gcode` turns the file into these numbers in one pass, and
the model is given the numbers, never the file. `printlab features FILE` prints
them; `printlab diagnose --gcode FILE --no-llm` prints exactly what a model
would be shown.

## 2. Hold each number against the limit that applies to it

A number alone says nothing. Flow means something against the hotend's melt
ceiling, a temperature against the maker's range, a line against the layer below
it, a limit against the thing it is meant to limit.

**On the worked case.** 280 °C is the top of the maker's 240 to 280 °C range.
Max volumetric speed was 65 mm³/s on a file that never asks for more than 40: a
limit that limits nothing. And on two layers of each cube, solid lines were laid
over empty space: 197 of 221 mm on one of them had no plastic below.

**In printlab.** This is `pl_diagnose::findings`. Each comparison is code, so it
happens the same way every time, and its result is a sentence with the numbers
in it. The page shows them under *What the file shows*. Two of these limits are not
in the file, and a person has to supply them: what the hotend melts, and what the
filament's maker says. Until the first is measured, a flow above it is a question
and not a fault, and it cannot put under-extrusion first.

## 3. Split the symptom before explaining it

Marks that look alike at arm's length have different causes. Separate them by
size and by place first, and explain each one on its own.

**On the worked case.** Hair-thin strings between parts are ooze on travel.
Strands 0.3 to 0.5 mm thick are the width of a printed line, which points at
lines laid over nothing and dragged loose, not at ooze. Zits on the walls were a
third thing again. Three marks, three explanations.

**In printlab.** The notes field asks for this in your own words: where the mark
is and how big it is. The model is told to describe only what it can localize
in a photo, and to treat the rest as something to test.

## 4. Count what could have caused it, and where

For each mechanism that could leave the mark, count its events in the file and
say where they fall. A face with the mark and none of the events clears the
mechanism. A face with hundreds of them indicts it.

**On the worked case.** 272 trips of 139 to 297 mm between parts, 51 m in all.
Outer-wall starts by face of a cube: 96, 54, 0 and 0. Zits all over a face with
no starts on it do not come from the seam.

**In printlab.** Trips, trips between parts, wall crossings, hard brakes on the
outer wall and gap-fill pieces are all counted from the file. Counting by face
of a part is not built: the file does not say which way a face points.

## 5. Rule a lever out with evidence, not preference

If a setting was already applied in full on the very moves that failed, it is
not the lever, however often it is the usual answer. Say so, with the number, so
nobody spends a print on it.

**On the worked case.** Every one of the long trips was retracted by the full
1.2 mm and still left a string. More retraction is not the fix.

**In printlab.** A finding can rule a setting out. The page lists those under
*Ruled out*, marked as measured, and a change that goes against one carries the
finding as a caution.

## 6. Say what the evidence cannot tell, then find the cheapest check

Some causes are not in the file at all: a damp spool, a worn nozzle, a loose
belt. Name them, and name the check that separates them without costing a print.
Take a "before" so the "after" means something.

**On the worked case.** Damp filament could not be ruled in or out from the
file. The check: purge 50 mm in the air at print temperature (`M83`, then
`G1 E50 F300`). Popping, steam or a blistered strand means damp. Do it before
drying and again after. Weighing the spool before and after gives a number too.

**In printlab.** The report has a *Check before you print* section for these,
quickest first, each with what it means if it happens and if it does not. Where
a test print really is needed, *Still open* names the cheapest one the leading
causes disagree about, and by how much.

## 7. Keep what was measured apart from what was inferred

Every statement has a source: the file, the printer, a photograph, what the
operator said, or general experience. Say which. An inference stated as a
measurement is how a wrong answer gets trusted.

**On the worked case.** Measured: 197 of 221 mm of a solid layer had nothing
under it. Inferred, and labelled as such: the thick strands in the photo are
those lines, judged from their thickness, length and position.

**In printlab.** Findings come from code and are shown as measured. Each cause
the model names carries where its evidence came from (`file`, `printer`,
`photo`, `notes` or `prior`), and the page prints that beside it.

## 8. Give every change a number, a place and a reason

A change is a setting, what it is now, what to set it to, where to click, and
the evidence for it. "Lower the temperature" is not a change. Where a value has
not been measured, say that instead of inventing one.

**On the worked case.** Nozzle temperature: 280 to 260 °C, the temperature the
maker printed its own test parts at. Max volumetric speed: 65 to 12 mm³/s,
which is 100 mm/s at this line size, the top of the maker's range. The gyroid
version had not been sliced, and the answer said so: its spans were unmeasured.

**In printlab.** "Now" is read from the settings block at the end of the file,
not taken on the model's word. The setting must exist in `pl-orca`'s catalog,
the click path is the one OrcaSlicer's settings tabs are built with, and a
change to the value a setting already has is dropped.

## 9. Change one thing, then measure

Order the list. Everything after the first item waits until the first has been
printed and looked at. Two changes at once teach nothing about either.

**On the worked case.** The first step was drying the spool, with the same purge
before and after, so that one change could be judged on its own.

**In printlab.** Changes arrive in order, with the first set apart and shown
whole. On a phone the later ones are a line each until they are opened.
`pl-ledger` refuses an experiment that moves two variables.

## 10. Treat a copied value as a guess

A default was chosen for somebody else's nozzle, and a value carried over from
another spool was measured for that spool. Find out where a number came from
before trusting it.

**On the worked case.** Pressure advance was 0.015, the same as the silk PLA
profile: carried over, never measured for this filament. Classic walls are
another slicer's default, chosen for a 0.42 mm line. This nozzle lays 0.69 mm,
and the file shows the cost: 1,222 separate pieces of gap fill, most under 2 mm.

**In printlab.** The report shows which profiles the file was sliced with. It
cannot see your other profiles, so whether a value was copied is still yours to
check.

## 11. Check that the lever is connected

A test that cannot change the outcome teaches the wrong lesson. Before pulling a
lever, confirm it reaches the thing: read what the setting really does, and
check that nothing downstream overwrites it.

**On the worked case.** "Apply gap fill: Nowhere" was already set, and the
slicer's own text says it does not reach the gap fill between walls. And the
file sets acceleration itself 8,408 times, so an acceleration limit typed at
the console would have lasted less than a second.

**In printlab.** A runtime line (`SET_PRESSURE_ADVANCE …`) is offered only where
it would last through this file. Where the file sets the same thing over and
over, or bakes retraction into its moves, the report says the change needs a
re-slice and why.

## 12. Keep the instrument and run it again

A fix is confirmed when the number that indicted the print moves, not when the
next print looks better. Run the same checks on the re-slice before printing it.

**On the worked case.** The parser was kept so the same counts can be run on the
re-slice: trips between parts, lines over nothing, gap-fill pieces. Whether a
change did what it was for is read from those.

**In printlab.** That is what this repository is. Slice again, send the file to
the printer, diagnose again: the findings are computed the same way, and the
ones you fixed should be gone. Every report is kept under *Reports*, so the two
can be read side by side.

## The rules, turned on the tool itself

The same rules found what was wrong with this program. Its analyzer was run on
the worked case's file and its numbers were held against the ones the slicer
writes in the file itself (rule 2). They did not agree. The layer count and the
filament length below are the slicer's own figures, from the file's header and
totals; the peak flow and the trip numbers are what the corrected analyzer
reads from the same file. The file is not in the repository, so these numbers
are from running both versions of the analyzer on it:

| The analyzer said | The right number | What was wrong |
|---|---|---|
| 14,950 layers | 80 | every Z hop was counted as a new layer |
| 7,688 mm of filament | 5,867.83 mm | the push after each retraction was counted as extrusion |
| peak flow 79.1 mm³/s | 39.5 mm³/s, in gap fill | that push was timed as flow, and a bare `G1 F…` line was ignored |
| 1,552 retractions, median travel 0.71 mm | 1,518, and 5.12 mm per trip | a trip made of several moves was counted as several trips |

A report built on the first column would have blamed the hotend for a flow that
never happened. So the comparison now runs on every file that states its totals,
and its result is in every report (rule 12). Tests in `check.rs` pin the two
miscounts on a small program: a hop is not a layer, the push after a retraction
is not filament, and an excess is forgiven only when it was laid before the
first layer. The setting names the model may use are checked against a list of
the keys OrcaSlicer 2.5 wrote into this print's file, copied into a test
(rule 11: twelve of the old names did not exist, so a change to one of them
could never have been found in the slicer).

## What the method cannot do

- **It measures what the file asked for, not what the print achieved.** Line
  width, corner radius and string mass need a calibrated camera
  ([`MEASUREMENT.md`](MEASUREMENT.md)). Until then the last word belongs to a
  test print.
- **It cannot see your spool, your nozzle or your belts.** Rule 6 exists because
  of that. A report that blames a slicer setting for wet filament is the
  failure this method is built to avoid.
- **It does not replace rule 9.** The list is ordered so that one print answers
  one question.
