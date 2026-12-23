# printlab as a service

The web product: a page where you pick a printer, pick the print that failed,
add some photos, and get back **the OrcaSlicer settings to change, in order**.

To see it before wiring anything up:

```sh
printlab serve --demo        # a built-in printer, a built-in failed print, a scripted model
```

Nothing is read, contacted or written in that mode, and the page says so in a
bar across the top. Everything else in this document is about the real thing.

This is the pragmatic front door to the closed loop in
[`DESIGN.md`](DESIGN.md). The loop wants a calibrated camera and a
fault-injection corpus. This wants a phone photo and a file that already failed.
It keeps the two rules that decide whether the output is advice or noise.

---

## 1. What it is, and what it is not

**It is** a constrained question-asking machine. `pl-gcode` turns the file into
kilobytes of numbers, `pl-orca` hands the model a vocabulary of settings that
actually exist, and `pl-diagnose` validates every recommendation against both
before you see it.

**It is not** a measurement. It does not know your line width; it knows what the
G-code asked for and what the hotend can melt. If the answer hinges on a
measurement you do not have, the report says so under *what this evidence cannot
tell you* — that section is not a disclaimer, it is the honest half of the
result.

One line from `DESIGN.md` still governs everything here: **the model is the
scientist, not the microscope.**

There is a second way in, which is the one most people will use: the
**Settings** tab. Model endpoint, API key, and the list of printers can all be
set from the browser, tested there, and saved there — no file editing, no
container restart. See [§4a](#4a-configuring-it-from-the-browser).

The rules a report follows are written down in [`DEBUGGING.md`](DEBUGGING.md),
given to the model in its instructions, and shown on the page's **Method** tab.
One list, in code, feeds all three.

```
  browser                    printlab                     model server
  --------                   --------                     ------------
  pick printer  ────────▶  /server/info + job history           (which print?)
  pick print    ────────▶  /server/files/.../<file>                (download)
  photos        ────────▶  Moonraker /printer/objects/query        (real config)
  notes         ────────▶  pl-gcode: features, flow, and a check
                                     against the slicer's own totals
  POST /api/jobs           pl-diagnose: findings (measured)
  ◀─── job id              pl-orca:  the setting catalog     ────▶  POST /v1/responses
  GET /api/jobs/{id}       pl-diagnose: aggregate N samples   ◀────  JSON verdict
  ◀─── stage, then         validate against the catalog and the file
       the report          save it to data/diagnoses.db
```

The diagnosis is a **job**. The page gets an id back at once and asks about it
until it is done, so a phone that locks its screen, or a tab that is closed,
loses nothing: the report is waiting under **Reports** when you come back.

## 2. What actually gets sent

| Part | Size | Notes |
|---|---|---|
| System instructions | ~21 KB | the rules, the method, the fault graph, the 64-setting catalog |
| Live Klipper state | < 2 KB | `configfile` sections that explain a defect: `[extruder] pressure_advance`, `[printer] max_accel`, nozzle diameter, shaper — plus current temperatures |
| What the file was sliced with | ~3 KB | the catalog's settings as the file's own settings block has them: this is where "now" comes from |
| What the file shows | 1–3 KB | the findings: each number held against its limit, heaviest first, as sentences |
| File digest | 2–5 KB | layers, height, filament, per-feature speed and flow, trips and retraction, what each solid layer rests on, wall crossings, worst 8 layers with byte offsets, the flow verdict, runtime overrides, and the check against the slicer's totals |
| The job you picked | < 300 B | status, how long it ran, layers, filament used, and Klipper's own failure text when there was one |
| Operator notes | your text | timing and conditions; "started after the filament change" is evidence no photo holds |
| Photos | your photos | skipped entirely if `llm.send_images` is false |

**The G-code file is never sent.** A 30 MB program in a context window buys
nothing and costs the model's attention; the digest is what it reasons over
(`DESIGN.md` §2 Layer B). Nothing is sent to anyone but the endpoint you
configured, and `store: false` is set so a hosted provider does not retain the
exchange either.

Check it yourself without spending a GPU minute:

```sh
printlab diagnose --gcode benchy.gcode --no-llm
```

That prints the exact evidence JSON, its byte count, and the file's byte count.
Add `--prompt` to print the words themselves, instructions and all. For a
4.2 MB, 80-layer file that is 19 KB of instructions and an 11 KB turn.

## 3. Why the answer is checkable

Eight constraints, each of which exists because its absence produced a bad answer:

1. **Names must come from the catalog.** `changes[].setting` is resolved through
   `pl_orca::find` — which knows the OrcaSlicer config key, the English UI label,
   and the aliases models type (`flow` → `filament_flow_ratio`, `pa` →
   `pressure_advance`, `jerk` → `default_jerk`, `perimeters` → `wall_loops`). A
   name that resolves to nothing is **dropped and listed**. Invented settings
   are visible, never silently trusted. The catalog's own keys are checked, in
   a test, against the keys OrcaSlicer 2.5 writes into a file: a catalog entry
   that does not exist in the slicer is the same mistake one level up.
2. **Values are clamped, and the clamp is reported.** `flow_ratio = 2.5` becomes
   `1.3` with a note saying it was clamped from 2.5, because a model reaching
   outside the sane envelope is information.
3. **Numbers are quantized to what you can dial in.** Speeds land on 1 mm/s,
   flow ratios on 0.005. Nobody types 62.5 mm/s.
4. **Every sample is counted.** `llm.samples` independent verdicts at nonzero
   temperature; the report shows *2 of 3 answers name stringing* and what the
   third named. One sample is labelled *unmeasured*, never confident.
5. **"Now" is read from the file.** The slicer appends every setting it used to
   the G-code. The current value in a change comes from there
   (`current_from: "file"`), and a change to the value a setting already has is
   dropped. A model asked for the current value of a setting it was never shown
   will supply one anyway.
6. **The file can argue back.** Findings are computed from the file before the
   model is asked anything. One that rules a setting out (*every trip that left
   a string was already retracted in full*) is listed under *ruled out*, and a
   change to that setting arrives with the finding attached as a caution.
7. **A runtime line is offered only where it would last.** If the file sets
   acceleration itself on every feature, with `SET_VELOCITY_LIMIT` or with
   `M204`, a value typed at the console is overwritten within a second, and the
   change says it needs a re-slice instead. A temperature may be set up to three
   times (a preheat, the first layer, the rest) before it counts as set per
   layer, and switching the heater off at the end does not count.
8. **The reading is checked.** OrcaSlicer, PrusaSlicer, Bambu Studio and Cura
   write their own layer count or filament length into the file.
   `pl_gcode::check` compares this program's counts with them on every file
   that has them. Layers agree within one; filament within 2% plus 5 mm, and
   the only excess allowed for is filament laid before the first layer (a purge
   line, which some slicers leave out of their total). Agreement is shown in the
   report's file section with this program's own numbers; a mismatch is the
   first finding and the first warning, because no number after it can be
   trusted for that file. A file that states neither is not called checked.

Then the part that makes this a scientific instrument rather than an oracle: each
cause must name **the metric it predicts and the value it expects**
(`line_width_mm: 0.33`). `pl_causal::rank_tests` scores the available test
artifacts by `separation × coverage / minutes`, so the report ends with
*"print `line_width_strip@1` — 3 minutes — because the two leading causes
disagree about line width by 0.14 mm"*. If no cause committed to a number, it
says *measure first* instead of pretending.

And when the fix is a runtime knob that would last through the file, the change
arrives with the Klipper line that tests it — `SET_PRESSURE_ADVANCE
ADVANCE=0.0425` — which turns a confirmation print into minutes with no
re-slice.

## 4. Deploy it

### With Docker Compose (the normal path)

```sh
cp .env.example .env      # printers, model URL, model id, key
docker compose up -d --build
open http://localhost:8130
```

Nothing is required to start: `docker run -p 8130:8130 canticle-printlab serve`
comes up with an empty fleet and no model endpoint, serves the page, and says so —
in the log, in `/healthz` (`ready: false`, `missing: [...]`), and in the status line
of the page. The console is then how you finish the setup, which is the only way a
browser-configured tool can work on a machine you have not shell-accessed yet.
A diagnosis from that state is refused with `412` and the words "open settings",
never answered from nothing.

`PRINTLAB_PRINTERS`, `PRINTLAB_LLM_BASE_URL` and `PRINTLAB_MODEL` remain the fast
path and `config/printlab.json` is where per-printer nozzle sizes, measured flow
curves and Moonraker API keys go. The compose file deliberately keeps `:?` guards
on the endpoint and model, so a compose deployment that forgot them fails at
`docker compose up` rather than booting something that cannot answer.

Two network facts that cost people an hour each:

- **`voron.local` will not resolve inside a bridge network on Linux.** mDNS does
  not cross it. Use an IP, or `network_mode: host`.
- **`127.0.0.1` inside the container is the container.** For a model server on
  the same host use `http://host.docker.internal:8000/v1` (mapped in
  `docker-compose.yml`) or the host's LAN address.

`docker compose up` prints the resolved config at startup, and:

```sh
docker compose exec printlab printlab doctor
```

answers, per printer, whether Moonraker is there and whether Klipper is `ready`;
whether the model endpoint lists the model id you configured; and how big the
prompt would be. Run it before blaming a diagnosis for a typo'd URL — that is
what it exists for.

### Dialects: Moonraker, Kalico, and what each answers

The API surface is one upstream's design that forks then diverge from. These are
the shapes printlab tries, in this order, and what breaks if you assume one:

| Need | Moonraker | Kalico (tested at v0.11.0) |
|---|---|---|
| health | `/server/info` → `result.klippy_state`, `klippy_connected`, `failed_components` | same |
| why klipper is unhappy | `/printer/info` → `result.state_message` | same (`state`, never `klippy_state`) |
| list G-code | `/server/files/directory?root=gcodes&dir=` → `result.{files,dirs}`; legacy `/server/files/gcodes` → **array** | `directory` answers; `/server/files/gcodes` **404s**; `/server/files/list` → array of `path`, no metadata |
| file metadata | in the listing | only `/server/files/metadata?filename=`, where `nozzle_diameter` is a **number**, not an array |
| download | `/server/files/gcodes/<file>` | same |
| history | `/server/history/jobs?limit&offset` → `count` = archive size | `/server/history/list?limit&start` — `offset` is **ignored**, `count` = page size |

So the client tries the modern path, falls back to the legacy one, accepts
`filename` or `path`, accepts a scalar or an array for nozzle diameters, and
computes `has_more` from whether the server actually reported a total. The fake
servers in `pl-printers` answer one path each and 404 everything else, because a
fake that answers any path with the same forgiving body is how a wrong URL ships
green: a healthy printer was reported as "klipper is unknown" for as long as the
tests had existed, `filament_used` read as 0 mm in every report, and the print
picker silently 404'd on the fork.

### 4a. Configuring it from the browser

The **Settings** tab:

- **Model** — base URL (the exact `/responses` URL is echoed under the field as
  you type), model id, API key, and under *Advanced*: answers per diagnosis,
  temperature, timeout, whether to send photos, whether to ask for a JSON
  schema, and notes about your printers that are added to every question.
  **Test the connection** asks `GET /models` of whatever you typed — free,
  instant, and it tells you whether your model id exists there *before* you
  spend a diagnosis finding out. The models it lists become the suggestions for
  the id field.
- **Printers** — add, edit, remove. Each has its own **Test**, which reports
  Klipper's state and how many G-code files it can see, so a typo is caught here
  and not in a diagnosis. Type a bare host (`192.168.1.50`) and it becomes
  `http://192.168.1.50:7125`. Per-printer Moonraker API keys are supported, and
  *let this service start prints on it* is a checkbox that is off by default.

Things the page does so that saving is safe:

- **Only what you changed is sent.** A value that came from the environment or
  the config file, and that you did not touch, stays theirs. Saving the model
  name does not pin the address too.
- **A key you did not type is kept, for its own address.** The page is never
  sent a saved key, so it cannot send one back. A printer saved without a key
  keeps the one it had; an empty key removes it, and there is a button for that.
  A printer is matched by its name, and a key goes only to the address it was
  saved for: rename a printer or give it a new address, and its key has to be
  typed again. The page says so beside the field before you save.
- **A measured ceiling curve is kept too.** The page has no field for its
  points. It says how many there are, and *Remove the curve* takes it away when
  you save (`clear_curves: ["NAME"]` over the API); one that is only left out is
  kept. A printer with a curve and no flat limit counts as measured: its limit
  field reads *from the curve*, and its prints are held to the curve at the
  temperature they are printed at.
- **What a filament's maker says** goes under *Filaments*: the name its profile
  has in the slicer (or enough of it), the nozzle temperature the maker
  recommends or tested at, and the top speed. A G-code file carries neither. With
  them a report holds the file against the maker's numbers and gives those
  numbers as the change, instead of a model's guess.
- **A test uses the saved key** for the saved address when you type none, and
  for no other address.
- **Numbers are checked before they are sent.** Answers per diagnosis is a
  whole number from 1 to 9, the timeout a whole number of seconds from 10 to
  1800, the temperature from 0 to 2. A field left empty keeps what is saved.
- **A draft survives a detour.** Leave the tab with unsaved changes and they are
  still there when you come back, with a dot on the tab to say so.

The fleet may be empty — that is what a first run looks like — and saving adds
printers to a running service with no restart. Removing every printer is allowed
too; the service keeps serving the page and reports itself not ready.

Precedence, highest first: **saved settings → environment → config file →
defaults**. *About this service*, at the bottom of the tab, says which values
came from where, because the answer to "I edited the compose file and nothing
happened" is usually *the saved settings won*, and the fix is **Reset to file
and environment**.

Saved settings live in `data/settings.json` (path: `overlay_path` in
`/api/settings`, override with `PRINTLAB_SETTINGS`), written **mode 0600** with a
comment saying what the file is. Your model API key is stored there so it survives
a restart, and it is never returned by any read endpoint — the page sees
`api_key_set: true` and nothing else. Writes are temp-file-then-rename, and a
patch that would leave an invalid config is refused with the field named, leaving
the running configuration untouched.

### 4b. The page on a phone

The page is written for a phone first and widened for a desk.

- **Navigation** is four tabs along the bottom, where a thumb reaches them:
  Diagnose, Reports, Method, Settings. On a wider screen they move to the top bar.
  Every view has an address (`#/report/<id>`, `#/reports`, …), so the back
  button works and a report can be bookmarked or sent to someone.
- **Controls** are 48 px tall, text fields are 16 px (iOS zooms into a smaller
  field and does not zoom back), and the Diagnose button stays in reach in a bar
  above the tabs. Safe-area insets are respected, so nothing sits under a notch
  or the home bar.
- **Photos**: *Take a photo* opens the camera; *Choose photos* opens the
  library. Each is reduced on the phone to 1600 px on its long edge and saved as
  JPEG before it is sent. That makes six photos a few megabytes, and it turns a
  HEIC from an iPhone into something the service accepts.
- **A run** shows the four stages it goes through and which answer of how many
  the model is on. Lock the phone or leave: the run is a job on the server, and
  the page finds it again. If the browser reloads the page in the meantime, it
  goes straight back to the run, or to its report.
- **A report** on a phone shows the first change whole, the later ones as one
  line each until they are tapped, and the lighter findings folded. On a wide
  screen everything is open, in two columns: what to do, and why to believe it.
- **Light and dark** follow the phone. Motion stops if the phone asks for
  reduced motion. The page prints as a plain report.
- **Add to Home Screen** works: there is a manifest and an icon.

Nothing is loaded from anywhere but the service itself — no fonts, no scripts,
no framework — so it works on a network with no way out, and a
`Content-Security-Policy` header holds the browser to that.

### Without Docker

```sh
cargo build --release --locked
PRINTLAB_PRINTERS=voron=http://192.168.1.50:7125 \
PRINTLAB_LLM_BASE_URL=http://192.168.1.90:8000/v1 \
PRINTLAB_MODEL=qwen2.5-vl:7b \
./target/release/printlab serve --bind 127.0.0.1:8130
```

The release binary is the entire application; the page, script and stylesheet are
embedded.

To work on the page, serve it from the source directory and it is read afresh on
every request: edit, reload, look, with no rebuild. Combined with the demo there
is nothing else to set up:

```sh
cargo run --bin printlab -- serve --demo --static crates/pl-web/static
```

### Trust and exposure

There is **no authentication**. It will happily serve your file list, delete your
reports and — if you set `allow_print_start` — start a print. Run outside a
container it listens on this computer only, until `web.bind`, `PRINTLAB_BIND` or
`--bind` says otherwise; the image sets `0.0.0.0:8130`, and the port you publish
decides who reaches it. Keep it on the LAN. If it must be
reachable from outside, put a reverse proxy with auth in front:

```nginx
location /printlab/ {
    proxy_pass http://127.0.0.1:8130/;
    proxy_set_header X-Forwarded-Host $host;
    proxy_set_header Authorization "";      # do not forward your proxy auth
    client_max_body_size 64m;                # six phone photos
}
```

Config precedence is **saved console settings > environment > file > defaults**
([§4a](#4a-configuring-it-from-the-browser)), and both `printlab doctor` and the
settings page name which one won for every field. A secret referenced by
`api_key_env` is resolved at load, and no read route echoes it: `/api/config`,
`/api/settings` and `/api/doctor` report `api_key_set: true` instead.

#### ufw will not gate this port

Docker publishes a port by installing its own DNAT and FORWARD rules, and ufw's
deny rules live in the INPUT chain those packets never reach. So `ufw deny
8130/tcp` — and `ufw allow 8130/tcp` — both do nothing: the console is reachable
from the LAN either way. Docker bypasses ufw for published ports, not the other way
round. The real options are a trusted network, loopback plus a proxy (map the port
as `127.0.0.1:8130:8130`), or filtering in `DOCKER-USER`, the one chain Docker
leaves alone:

```bash
# one rule: refuse 8130 from anywhere but this subnet. `eth0` and the net are
# yours; DOCKER-USER contents survive `docker restart` but not a reboot unless
# you persist them (iptables-persistent), and Docker recreates the chain itself.
sudo iptables -I DOCKER-USER 1 -i eth0 '!' -s 192.168.8.0/24 -p tcp --dport 8130 -j DROP
```

`network_mode: host` is the exception, and the reason the compose file warns about
it: then there is no DNAT, the service listens in the host's own namespace, and ufw
is in its INPUT path — there, an allow rule genuinely is needed.

## 5. HTTP API

| Route | Method | Purpose |
|---|---|---|
| `/` | GET | the page |
| `/app.js`, `/style.css`, `/icon.svg`, `/manifest.webmanifest` | GET | the page's own files |
| `/healthz` | GET | liveness plus readiness: `ready`, `missing[]`, printer count, model, `demo`, `version` |
| `/api/config` | GET | printers, model, limits, `demo`, `version` — secrets removed |
| `/api/printers` | GET | health of every printer, asked at once, with `ok` resolved |
| `/api/printers/{name}/files?q=` | GET | G-code listing, newest first, up to 300 |
| `/api/printers/{name}/history?limit=&offset=&q=` | GET | recent print jobs, newest first; default `limit=5`, `q` searches the last 200, and `searched` says how many it read (fewer when the history is shorter) |
| `/api/jobs` | POST | start a diagnosis: the same body as `/api/diagnose`, answered at once with `202` and a job; `429` while three diagnoses are in flight, whichever route started them, since each holds its photos and its program until it ends |
| `/api/jobs/{id}` | GET | where a job has got to (`stage`, `elapsed_s`), then its `report`, or its `error` and `http_status` |
| `/api/reports` | GET | the kept reports, newest first: search, filter by printer, a page at a time |
| `/api/reports/{id}` | GET, DELETE | one report as the diagnose route returned it; delete it for good |
| `/api/reports/delete` | POST | delete several: `{"ids": [...]}`, 100 at most |
| `/api/diagnose` | POST | the same diagnosis in one request: `{printer, filename, notes, images[], source?, gcode?}` → report; counts toward the same limit of three, as does the upload route below |
| `/api/diagnose/upload` | POST | multipart: `printer`, `filename`, `notes`, `gcode`, `images` |
| `/api/method` | GET | the rules a report follows, as the Method tab shows them |
| `/api/catalog` | GET | the setting catalog the model may name, as JSON |
| `/api/settings` | GET | the effective config, redacted, with provenance per field |
| `/api/settings` | PUT/POST | save changes and apply them immediately |
| `/api/settings/reset` | POST | delete the overlay, fall back to file + environment |
| `/api/settings/test/printer` | POST | probe `{url, api_key}` without saving it |
| `/api/settings/test/llm` | POST | probe `{base_url, api_key, model}`: does it answer, does it have that model |
| `/api/printers/{name}/start` | POST | start a job; 403 unless that printer opted in |
| `/api/doctor` | GET | wiring report: printers, model, prompt size |

A job is `{id, status, stage, samples, printer, file, elapsed_s}`. `status` is
`running`, `done` or `failed`. `stage` is one of `reading`, `measuring`,
`asking` (with `sample` and `of`) and `checking`. A failed job carries the
`http_status` and `error` the one-request route would have answered with. Jobs
are kept in memory; a finished report is also in the report store, which is
where `/api/reports` finds it after a restart.

`GET /api/reports` takes `q`, `printer`, `limit` (100 at most), `offset` and
`tz`, and answers `{reports, total, all, offset, limit, has_more, printers}`.
Every word in `q` has to appear, in any case and as part of a longer word: in
the file name, the printer, the filament profile, the model, the summary, the
faults, the changes, your notes or the id. The findings are not searched; every
report on a file with walls mentions a wall. A `2026-12-22` or `2026-12` in `q`
is a day or a month, on a clock `tz` minutes east of UTC. `printer=` with nothing
after it means the reports made without a printer. `printers` counts the matches
of each printer.

A delete is for good: the row is overwritten on disk, the photos saved beside it
go, and so does its line in the record it was read in from (§7).

A request that changes something and says it comes from another website's page is
refused with a 403. There is no sign-in, so without this any page open in a
browser on your network could press the buttons. Behind a plain-http proxy that
rewrites `Host`, pass the original on in `X-Forwarded-Host`.

Every response carries `Content-Security-Policy` (the page's own script and
stylesheet, nothing inline, nothing from elsewhere), `X-Content-Type-Options:
nosniff` and `Referrer-Policy: no-referrer`. API answers are `no-store`; the
page's files are `no-cache`, so an upgrade is seen on the next load.

Layers are counted from 0 in JSON (`layer`, `at_layer`) and from 1 in anything
written for a person, which is the number a slicer's preview shows.

`gcode` on either diagnose route takes a program as text, so a Klipper macro or a
shell script can ask a question with no printer involved. `source` carries the job
the photos came from (as returned by the history route) and becomes a labelled
evidence section — including Klipper's own failure text, which the prompt tells the
model outranks its reading of a photograph.

From a shell:

```sh
curl -F printer=voron -F filename=benchy.gcode -F notes='left wall only' \
     -F images=@wall.jpg -F images=@top.jpg \
     http://localhost:8130/api/diagnose | jq -r .text
```

The report carries `text` (the same rendering the CLI prints), `diagnosis`
(causes, changes, what was ruled out, checks, rejections, ambiguity, agreement),
`recommended_tests`, `evidence` (the findings, the file's numbers, the settings
it was sliced with, the printer's state) and `warnings`.

## 6. Reading the answer

A report is laid out in the order it is used. On a phone it is one column in
this order; on a wide screen the evidence sits beside the changes.

- **The verdict** — what went wrong, in a sentence, with the print it is about.
  Under it, a row of boxes: how many answers there were and how many named the
  same fault. *One answer* is a warning about the configuration, not about you.
  Anything else to keep in mind (an assumed melt ceiling, an unreachable
  printer, photos that were not sent) is listed right there.
- **Change in OrcaSlicer, one at a time, in this order** — the first entry is the
  one to make now: the old value struck through, the new one beside it, the tabs
  to click through, and why. Everything after it is *only* worth trying after
  the first has been printed and looked at. *Now, read from the file* means the
  old value came from the file's own settings and not from the model. A change
  the file argues against says so in a yellow box. A change marked *from the
  file* is one no answer named and a finding calls for by itself; *the maker's
  figure* stands in place of the number the model gave. Where a change can be tried
  without slicing again, the Klipper line is there with a copy button.
- **Check before you print** — things that cost no print and could change the
  plan: what to do, and what it means if it happens and if it does not.
- **Numbers this report did without** — a melt ceiling that was assumed, a
  filament whose maker's figures were never entered. Each has a button to the
  field it belongs in, and goes away once it is filled.
- **Ruled out** — settings not to spend a print on, each marked as measured from
  the file or as the model's reading.
- **Still open** — the pair of causes this evidence cannot separate, the
  measurement that would, and the prints that would settle it: OrcaSlicer's own
  calibration for a number nobody measured, and the cheapest test the leading
  causes disagree about, with the command that generates it.
- **What the file shows** — the findings, computed from the G-code. A filled
  mark weighs most. These are facts about the file; nothing here was judged from
  a photograph.
- **Flow, by what was being printed** — for each kind of line, the flow it
  usually asks for and the most it ever asks for, against what the hotend melts.
  A bar past the line is a feature the hotend cannot keep up with.
- **The file** — layers, filament, parts, trips, retractions, and the line that
  says the analyzer's counts match the slicer's own. Below it, the settings the
  file was sliced with.
- **What the model thinks is wrong** — causes with confidences, each tagged with
  where its evidence came from. Treated as ordinal: the ordering is the signal,
  the number is decoration.

On a phone the last of these, and *Still open*, are a heading each until they are
tapped.

At the bottom: copy the report as text, share it, print it, the evidence in full,
and *Delete this report*. **Reports** searches all of them, filters by printer,
and deletes several at once with *Select*.

A melt ceiling that is assumed cannot make under-extrusion the first cause. The
model is told so, and an answer that does it anyway, with nothing but that ceiling
behind it, has the cause moved below the ones the file does show. The report says
when that was done.

## 7. When it is wrong

It will be wrong in recognizable ways. Known failure modes, all of them
structural:

| Symptom | What happened | What to do |
|---|---|---|
| Confident advice from one photo | `samples: 1`, so nothing measured the spread | set `PRINTLAB_SAMPLES=3` |
| Every sample names a different fault | the evidence genuinely does not identify the cause | print the recommended test; that is the answer |
| Photos ignored | text-only model, or `send_images: 0` | use a vision model, or accept a numbers-only answer |
| `422 json_schema is not supported` | the server does not implement structured output | `PRINTLAB_LLM_JSON_SCHEMA=0` |
| `the answer was cut off at N tokens` | a model that thinks before it answers spent its allowance on that | raise *Longest answer* in Settings |
| `reply carried no text; top-level keys: …` | the endpoint is not the Responses API | point `base_url` at `/v1`, not `/v1/chat/completions` |
| Blames a slicer setting for wet filament | it cannot know; nothing in the evidence says "hours since dried" | say so in the notes; the prompt tells the model to route that to `measurements_needed` |
| Flow verdict contradicts experience | the melt ceiling is `ASSUMED` | measure it, put it in the printer's *Hotend limit* field in Settings |
| "The reading of this file does not match the slicer's" | the analyzer miscounted layers or filament for this slicer's dialect | believe nothing measured in that report; run `printlab features FILE` and file the mismatch with the G-code |
| The page shows a run as lost | the service restarted while it ran; jobs are in memory | start it again; a finished report would be under Reports |

### Where reports are kept

In one SQLite file beside `web.record_path`, under the same name with `.db`:
`data/diagnoses.db`. Copy that file and you have a backup. The setting still names
a `.jsonl` file because that is what reports used to be kept in, and one found
there at start-up is read in: all of it or none, and then renamed to
`diagnoses.jsonl.imported`. Nothing reads that file again, except that a report
you delete is struck from it too. Remove it once you are happy: it doubles the space
the old reports take. To go back to an older version, export the store to
`data/diagnoses.jsonl` first (below); that version reads it, and coming forward
again reads in only what is new.

```sh
printlab reports export --out reports.jsonl     # every report, one JSON line each
docker compose exec printlab printlab reports export | jq -r .diagnosis.agreement.primary
```

Each line has the file's numbers, the printer's config, the verdict and the
agreement: the beginning of the corpus `DESIGN.md` §4 asks for. When you know what
actually caused a print, label its line in an export. After a few dozen labelled
runs you can report a top-1 accuracy for this pipeline instead of an opinion about
it, which was the whole complaint that started the project.

## 8. Where this ends up

The service is deliberately the first thing that works end to end, not the
design's final form. Next, in the order that pays:

1. `pl-measure-opencv` implementing `pl_measure::PhysicalMeasure` — ArUco
   pixel→mm, line width, corner radius. Until then the numbers describe the
   *request*, not the *result*, and the loop's accept/reject gate has nothing to
   compare against.
2. Labelled runs from `printlab reports export` → measured accuracy → a gradient
   boosted model over the same features, which will probably beat the VLM
   offline, at zero cost per call.
3. `examples/klipper/printlab.cfg`'s first-layer watch feeding snapshots into the
   same evidence bundle, so the answer arrives at layer 8 instead of hour 5.
