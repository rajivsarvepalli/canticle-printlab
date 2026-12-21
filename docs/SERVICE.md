# printlab as a service

The web product: a page where you pick a printer, pick the G-code that failed,
drop some photos, and get back **the OrcaSlicer settings to change, in order**.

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

There is a second way in, which is the one most people will use: the **console**
(`settings` in the header). Model endpoint, API key, and the list of printers can
all be set from the browser, tested there, and saved there — no file editing, no
container restart. See [§4a](#4a-configuring-it-from-the-browser).

```
  browser                    printlab                     model server
  --------                   --------                     ------------
  pick printer  ────────▶  /server/info + job history           (which print?)
  pick print    ────────▶  /server/files/.../<file>                (download)
  photos        ────────▶  Moonraker /printer/objects/query        (real config)
  notes         ────────▶  pl-gcode: features + volumetric flow
                           pl-orca:  the setting catalog     ────▶  POST /v1/responses
                           pl-diagnose: aggregate N samples   ◀────  JSON verdict
                           validate against the catalog
  report        ◀───────   record one line to data/diagnoses.jsonl
```

## 2. What actually gets sent

| Part | Size | Notes |
|---|---|---|
| System instructions | ~14 KB | the rules, the fault graph, the 56-setting catalog |
| Live Klipper state | < 2 KB | `configfile` sections that explain a defect: `[extruder] pressure_advance`, `[printer] max_accel`, nozzle diameter, shaper — plus current temperatures |
| File digest | < 2 KB | layers, height, filament, est. minutes, retractions, median travel, worst 8 layers with byte offsets, the volumetric-flow verdict, runtime overrides |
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

## 3. Why the answer is checkable

Four constraints, each of which exists because its absence produced a bad answer:

1. **Names must come from the catalog.** `changes[].setting` is resolved through
   `pl_orca::find` — which knows the OrcaSlicer config key, the English UI label,
   and the aliases models type (`flow` → `filament_flow_ratio`, `pa` →
   `pressure_advance`, `jerk` → `default_jerk`, `wall_loops` → `walls_num`). A
   name that resolves to nothing is **dropped and listed** under *suggested but
   not usable*. Invented settings are visible, never silently trusted.
2. **Values are clamped, and the clamp is reported.** `flow_ratio = 2.5` becomes
   `1.3` with a note saying it was clamped from 2.5, because a model reaching
   outside the sane envelope is information.
3. **Numbers are quantized to what you can dial in.** Speeds land on 1 mm/s,
   flow ratios on 0.005. Nobody types 62.5 mm/s.
4. **Every sample is counted.** `llm.samples` independent verdicts at nonzero
   temperature; the report shows `2/3 agree on under_extrusion` and lists each
   sample's top fault. One sample is labelled *unmeasured*, never confident.

Then the part that makes this a scientific instrument rather than an oracle: each
cause must name **the metric it predicts and the value it expects**
(`line_width_mm: 0.33`). `pl_causal::rank_tests` scores the available test
artifacts by `separation × coverage / minutes`, so the report ends with
*"print `line_width_strip@1` — 3 minutes — because the two leading causes
disagree about line width by 0.14 mm"*. If no cause committed to a number, it
says *measure first* instead of pretending.

And when the fix is a runtime knob, the change arrives with the Klipper line that
tests it — `SET_PRESSURE_ADVANCE ADVANCE=0.0425` — which turns a confirmation
print into minutes with no re-slice.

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

The header's **settings** button opens the console:

- **Model endpoint** — base URL (the exact `/responses` URL is echoed under the
  field as you type), model id, API key, samples, temperature, timeout, whether
  to attach photos, whether to ask for a JSON schema, and fleet notes that are
  appended to the system prompt. **Test connection** hits `GET /models` on whatever
  you typed — free, instant, and it tells you whether your model id actually
  exists there *before* you spend a diagnosis finding out. The models it lists
  become the dropdown for the id field.
- **Printers** — add, edit, remove. Each row has its own **test**, which reports
  Klipper's state and how many G-code files it can see, so a typo is caught here
  rather than in a diagnosis. Per-printer Moonraker API keys are supported, and
  `allow_print_start` is a checkbox that is off by default.

The fleet may be empty — that is what a first run looks like — and saving from the
console adds printers to a running service with no restart. Removing every printer
is allowed too; the service keeps serving the page and reports itself not ready.

Precedence, highest first: **saved settings → environment → config file →
defaults**. Everything in the page shows where a value came from
(`llm.model: saved in settings`, `web.bind: environment`), because the answer to
"I edited the compose file and nothing happened" is usually *the console won*, and
the fix is the **reset to file + env** button.

Saved settings live in `data/settings.json` (path: `overlay_path` in
`/api/settings`, override with `PRINTLAB_SETTINGS`), written **mode 0600** with a
comment saying what the file is. Your model API key is stored there so it survives
a restart, and it is never returned by any read endpoint — the UI sees
`api_key_set: true` and nothing else. Writes are temp-file-then-rename, and a
patch that would leave an invalid config is refused with the field named, leaving
the running configuration untouched.

Mobile: one column, 16 px inputs (iOS zooms a smaller field on focus), 44 px tap
targets, a sticky Diagnose bar, `capture` so the camera is a first-class option,
and paste-from-clipboard for photos. The result panel scrolls into view after a run.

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

### Trust and exposure

There is **no authentication**. It will happily serve your file list and — if you
set `allow_print_start` — start a print. Keep it on the LAN. If it must be
reachable from outside, put a reverse proxy with auth in front:

```nginx
location /printlab/ {
    proxy_pass http://127.0.0.1:8130/;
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
| `/healthz` | GET | liveness plus readiness: `ready`, `missing[]`, printer count, model |
| `/api/config` | GET | printers, model, limits — secrets removed |
| `/api/printers` | GET | health of every printer, with `ok` resolved |
| `/api/printers/{name}/files?q=` | GET | G-code listing, newest first, up to 300 |
| `/api/printers/{name}/history?limit=&offset=&q=` | GET | recent print jobs, newest first; default `limit=5`, `q` searches the last 200 |
| `/api/settings` | GET | the effective config, redacted, with provenance per field |
| `/api/settings` | PUT/POST | save console changes and apply them immediately |
| `/api/settings/reset` | POST | delete the overlay, fall back to file + environment |
| `/api/settings/test/printer` | POST | probe `{url, api_key}` without saving it |
| `/api/settings/test/llm` | POST | probe `{base_url, api_key, model}`: does it answer, does it have that model |
| `/api/printers/{name}/start` | POST | start a job; 403 unless that printer opted in |
| `/api/diagnose` | POST | JSON: `{printer, filename, notes, images[], source?, gcode?}` → report |
| `/api/diagnose/upload` | POST | multipart: `printer`, `filename`, `notes`, `gcode`, `images` |
| `/api/catalog` | GET | the setting catalog the model may name, as JSON |
| `/api/doctor` | GET | wiring report: printers, model, prompt size |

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
(causes, changes, rejections, ambiguity, agreement), `recommended_tests`,
`evidence` (exactly what the model saw), and `warnings`.

## 6. Reading the answer

- **Badges** — sample agreement, model, seconds, photo count. `1 sample — no
  agreement measured` is a warning about the configuration, not about you.
- **Change in OrcaSlicer, one at a time, in this order** — the first entry is the
  one to try. Everything after it is *only* worth trying after the first has been
  measured. Items with a `test now, no re-slice` line need no new slice.
- **What it thinks is wrong** — causes with confidences. Treated as ordinal: the
  ordering is the signal, the number is decoration.
- **The print that settles it** — the cheapest artifact whose measurement the
  leading causes disagree about, with the `printlab sweep` command that generates
  it.
- **What this evidence cannot tell you** — the pair it cannot separate and the
  measurement, in units, that would. This is the most actionable box on the page
  and the one people skip.
- **Suggested but not usable** — the model's inventions, named.
- **Warnings** — assumed melt ceiling, printer unreachable, photos uploaded to a
  text-only endpoint, a sample that failed to parse.

## 7. When it is wrong

It will be wrong in recognizable ways. Known failure modes, all of them
structural:

| Symptom | What happened | What to do |
|---|---|---|
| Confident advice from one photo | `samples: 1`, so nothing measured the spread | set `PRINTLAB_SAMPLES=3` |
| Every sample names a different fault | the evidence genuinely does not identify the cause | print the recommended test; that is the answer |
| Photos ignored | text-only model, or `send_images: 0` | use a vision model, or accept a numbers-only answer |
| `422 json_schema is not supported` | the server does not implement structured output | `PRINTLAB_LLM_JSON_SCHEMA=0` |
| `reply carried no text; top-level keys: …` | the endpoint is not the Responses API | point `base_url` at `/v1`, not `/v1/chat/completions` |
| Blames a slicer setting for wet filament | it cannot know; nothing in the evidence says "hours since dried" | say so in the notes; the prompt tells the model to route that to `measurements_needed` |
| Flow verdict contradicts experience | the melt ceiling is `ASSUMED` | measure it, put `max_volumetric_speed_mm3_s` in the printer entry |

Every run appends one line to `web.record_path` — the file's numbers, the
printer's config, the verdict, the agreement. That JSONL is the beginning of the
corpus `DESIGN.md` §4 asks for. When you know what actually caused a print, edit
the line: after a few dozen labelled runs you can report a top-1 accuracy for
this pipeline instead of an opinion about it, which was the whole complaint that
started the project.

## 8. Where this ends up

The service is deliberately the first thing that works end to end, not the
design's final form. Next, in the order that pays:

1. `pl-measure-opencv` implementing `pl_measure::PhysicalMeasure` — ArUco
   pixel→mm, line width, corner radius. Until then the numbers describe the
   *request*, not the *result*, and the loop's accept/reject gate has nothing to
   compare against.
2. Labelled runs in `data/diagnoses.jsonl` → measured accuracy → a gradient
   boosted model over the same features, which will probably beat the VLM
   offline, at zero cost per call.
3. `examples/klipper/printlab.cfg`'s first-layer watch feeding snapshots into the
   same evidence bundle, so the answer arrives at layer 8 instead of hour 5.
