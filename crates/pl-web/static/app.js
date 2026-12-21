// printlab — the page's whole brain. No framework, no build step, no CDN.
//
// Two views: diagnose (the reason the page exists) and settings (configure the
// model endpoint and the printer fleet from the browser instead of a YAML file).
//
// Every string that came from the model or from a printer is inserted with
// textContent, never as HTML: a filename or a verdict that contains markup
// cannot make this page execute it.

const el = (tag, cls, text) => {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text !== undefined && text !== null) n.textContent = String(text);
  return n;
};

const $ = (id) => document.getElementById(id);
const state = {
  cfg: null,
  printers: [],
  printer: null,
  health: {},
  prints: [],
  printsTotal: 0,
  printsHasMore: false,
  printsOffset: 0,
  printsQuery: "",
  printsSearched: null,
  file: null,
  source: null,
  files: [],
  images: [],
  busy: false,
  view: "diagnose",
  draft: null,
  draftPrinters: [],
  keyTouched: false,
};

async function api(path, opts) {
  const res = await fetch(path, opts);
  const text = await res.text();
  let body;
  try {
    body = text ? JSON.parse(text) : {};
  } catch {
    body = { error: text.slice(0, 400) };
  }
  if (!res.ok) throw new Error(body.error || `${res.status} ${res.statusText}`);
  return body;
}

// ---------------------------------------------------------------------------
// formatting
// ---------------------------------------------------------------------------

const fmtBytes = (n) =>
  !n ? "0 B" : n >= 1048576 ? `${(n / 1048576).toFixed(1)} MiB` : `${(n / 1024).toFixed(0)} KiB`;

function fmtAge(seconds) {
  if (!seconds) return "";
  const days = Date.now() / 1000 - seconds;
  const mins = days / 60;
  if (mins < 60) return `${Math.max(0, Math.round(mins))} min ago`;
  if (mins < 60 * 48) return `${Math.round(mins / 60)} h ago`;
  if (mins < 60 * 24 * 365) return `${Math.round(mins / 1440)} d ago`;
  return new Date(seconds * 1000).toLocaleDateString();
}

function fmtMinutes(s) {
  if (!s) return "";
  const h = Math.floor(s / 3600);
  const m = Math.round((s % 3600) / 60);
  return h ? `${h}h${String(m).padStart(2, "0")}` : `${m}m`;
}

const shortName = (path) => path.split("/").pop();

// ---------------------------------------------------------------------------
// startup
// ---------------------------------------------------------------------------

async function boot() {
  try {
    state.cfg = await api("/api/config");
  } catch (e) {
    setResult(`service unreachable: ${e.message}`);
    return;
  }
  state.printers = state.cfg.printers || [];
  if (!state.printers.some((p) => p.name === state.printer)) {
    state.printer = null;
    state.file = null;
    state.source = null;
  }
  showModel();
  // Booting empty is supported: the console finishes the setup. Say what is
  // missing in the same words the log used, before anything else fills the line.
  const missing = state.cfg.missing || [];
  if (missing.length) status(missing.join(" · "));
  $("nav-settings").classList.toggle("needs-attention", missing.length > 0);
  $("record-note").textContent = state.cfg.recording
    ? `runs are recorded to ${state.cfg.recording}`
    : "runs are not recorded";

  if (!state.printers.length) {
    $("printer-name").textContent = "no printers configured";
    $("printer-hint").textContent = "open settings to add one";
    $("prints").replaceChildren(el("li", "empty", "add a printer in settings"));
    return;
  }
  selectPrinter(state.printers[0].name);
  refreshHealth();
}

function showModel() {
  const llm = state.cfg.llm;
  const set = llm.base_url && llm.model;
  $("model").textContent = set ? llm.model : "model not set";
  $("model").title = set
    ? `${llm.responses_url}\nsamples ${llm.samples} @ T${llm.temperature}, photos ${
        llm.send_images ? "on" : "off"
      }, key ${llm.api_key_set ? "set" : "none"}`
    : "open settings and set the model endpoint";
}

async function refreshHealth() {
  try {
    const list = await api("/api/printers");
    state.health = {};
    for (const h of list) state.health[h.name] = h;
    renderPrinterCombo();
  } catch {
    /* health is decoration; the dots stay grey if it fails */
  }
}

// ---------------------------------------------------------------------------
// printer combobox — searchable, keyboard-driven, works with a thumb
// ---------------------------------------------------------------------------

function currentPrinter() {
  return state.printers.find((p) => p.name === state.printer) || null;
}

function renderPrinterCombo() {
  const p = currentPrinter();
  const h = p && state.health[p.name];
  $("printer-name").textContent = p ? p.label || p.name : "no printer selected";
  $("printer-dot").className = `dot ${!h ? "unknown" : h.ok ? "ok" : h.moonraker ? "unknown" : "bad"}`;
  $("printer-dot").title = h ? h.problem || (h.ok ? "ready" : h.klippy_state) : "status unknown";
  $("printer-state").textContent = p
    ? `${p.nozzle_mm} mm · ${p.ceiling_measured ? "" : "~"}${p.ceiling_mm3_s} mm³/s`
    : "";
  $("printer-hint").textContent = h
    ? h.ok
      ? `klipper ${h.klippy_state}`
      : h.problem || `klipper ${h.klippy_state}`
    : "";

  const q = $("printer-search").value.trim().toLowerCase();
  const list = $("printer-list");
  list.replaceChildren();
  for (const cand of state.printers) {
    const hay = `${cand.name} ${cand.label || ""} ${cand.url}`.toLowerCase();
    if (q && !hay.includes(q)) continue;
    const li = el("li");
    li.setAttribute("role", "option");
    li.setAttribute("aria-selected", String(cand.name === state.printer));
    const hc = state.health[cand.name];
    li.appendChild(
      el("span", `dot ${!hc ? "unknown" : hc.ok ? "ok" : hc.moonraker ? "unknown" : "bad"}`)
    );
    const mid = el("span");
    mid.appendChild(el("span", "cname", cand.label || cand.name));
    mid.appendChild(el("div", "cmeta", `${cand.name} · ${cand.url}`));
    li.appendChild(mid);
    li.appendChild(el("span", "cmeta", `${cand.nozzle_mm} mm`));
    li.addEventListener("click", () => {
      selectPrinter(cand.name);
      closeCombo();
    });
    list.appendChild(li);
  }
  if (!list.children.length) list.appendChild(el("li", "empty", `no printer matches “${q}”`));
}

function openCombo() {
  $("printer-panel").hidden = false;
  $("printer-button").setAttribute("aria-expanded", "true");
  $("printer-search").focus();
  $("printer-search").select();
}

function closeCombo() {
  $("printer-panel").hidden = true;
  $("printer-button").setAttribute("aria-expanded", "false");
}

function selectPrinter(name) {
  if (state.printer === name) return;
  state.printer = name;
  state.file = null;
  state.source = null;
  state.prints = [];
  state.printsOffset = 0;
  state.printsQuery = "";
  state.files = [];
  $("print-search").value = "";
  renderPrinterCombo();
  loadHistory();
  loadFiles();
  sync();
}

$("printer-button").addEventListener("click", () => {
  $("printer-panel").hidden ? openCombo() : closeCombo();
});
$("printer-search").addEventListener("input", renderPrinterCombo);
$("printer-search").addEventListener("keydown", (ev) => {
  const first = $("printer-list").querySelector('li[role="option"]');
  if (ev.key === "Enter" && first) {
    ev.preventDefault();
    first.click();
  } else if (ev.key === "Escape") {
    closeCombo();
    $("printer-button").focus();
  }
});
document.addEventListener("click", (ev) => {
  if (!$("printer-combo").contains(ev.target)) closeCombo();
});

// ---------------------------------------------------------------------------
// print history: "which print are these photos from?"
// ---------------------------------------------------------------------------

let historyTimer = null;

async function loadHistory({ append = false, query = null } = {}) {
  if (!state.printer) return;
  const q = query === null ? state.printsQuery : query.trim();
  const offset = append ? state.prints.length : 0;
  const list = $("prints");
  if (!append) list.replaceChildren(el("li", "empty", "reading this printer's history…"));
  const params = new URLSearchParams({ limit: "5", offset: String(offset) });
  if (q) params.set("q", q);
  try {
    const body = await api(`/api/printers/${encodeURIComponent(state.printer)}/history?${params}`);
    state.printsQuery = q;
    state.printsTotal = body.total ?? 0;
    state.printsSearched = body.searched ?? null;
    // The server decides whether another page is worth asking for: Moonraker
    // reports the size of the archive, Kalico only the size of the page, and a
    // "load more" that re-sends the same five jobs is worse than no button.
    state.printsHasMore = Boolean(body.has_more);
    state.prints = append ? state.prints.concat(body.jobs) : body.jobs;
    drawPrints();
  } catch (e) {
    list.replaceChildren(el("li", "empty", `no history available: ${e.message}`));
    state.prints = [];
    state.printsTotal = 0;
    state.printsHasMore = false;
  }
}

function drawPrints() {
  const list = $("prints");
  list.replaceChildren();
  if (!state.prints.length) {
    list.appendChild(
      el("li", "empty", state.printsQuery ? "no prints match that" : "this printer has no history yet")
    );
    $("more").hidden = true;
    $("history-note").textContent = "";
    return;
  }
  for (const job of state.prints) {
    const li = el("li", "print");
    li.setAttribute("aria-selected", String(state.file === job.filename && state.source?.job_id === job.job_id));
    li.tabIndex = 0;
    const head = el("div", "pname");
    head.appendChild(el("span", null, shortName(job.filename)));
    li.appendChild(head);
    const meta = el("div", "pmeta");
    meta.appendChild(el("span", `tag-status ${job.status}`, job.status));
    meta.appendChild(el("span", null, fmtAge(job.end_time || job.start_time)));
    if (job.print_duration) meta.appendChild(el("span", null, fmtMinutes(job.print_duration)));
    if (job.layer_count) meta.appendChild(el("span", null, `${Math.round(job.layer_count)} layers`));
    if (job.layer_height) meta.appendChild(el("span", null, `${job.layer_height} mm`));
    if (job.filename.includes("/")) meta.appendChild(el("span", null, job.filename));
    li.appendChild(meta);
    if (job.message) li.appendChild(el("div", "pmsg", job.message));
    if (!job.exists) li.appendChild(el("div", "pmsg", "file no longer on the printer"));
    const pick = () => pickPrint(job);
    li.addEventListener("click", pick);
    li.addEventListener("keydown", (ev) => {
      if (ev.key === "Enter" || ev.key === " ") {
        ev.preventDefault();
        pick();
      }
    });
    list.appendChild(li);
  }
  $("more").hidden = !state.printsHasMore;
  $("history-note").textContent = state.printsQuery
    ? `${state.prints.length} of ${state.printsTotal} matches (searched the last ${state.printsSearched || 200} jobs)`
    : state.printsTotal > state.prints.length
      ? `${state.prints.length} of ${state.printsTotal} recorded`
      : `${state.prints.length} most recent`;
}

function pickPrint(job) {
  state.file = job.filename;
  state.source = job;
  drawPrints();
  drawFiles();
  sync();
}

$("print-search").addEventListener("input", () => {
  clearTimeout(historyTimer);
  historyTimer = setTimeout(() => loadHistory({ query: $("print-search").value }), 320);
});
$("more").addEventListener("click", () => loadHistory({ append: true }));

// ---------------------------------------------------------------------------
// the file browser, for a print that is not in the history
// ---------------------------------------------------------------------------

async function loadFiles() {
  const list = $("files");
  list.replaceChildren(el("li", "empty", "reading gcodes/…"));
  try {
    const body = await api(`/api/printers/${encodeURIComponent(state.printer)}/files`);
    state.files = body.files || [];
    drawFiles();
  } catch (e) {
    list.replaceChildren(el("li", "empty", `could not list files: ${e.message}`));
  }
}

function drawFiles() {
  const list = $("files");
  if (!list) return;
  const q = $("file-search").value.trim().toLowerCase();
  const shown = state.files.filter((f) => !q || f.filename.toLowerCase().includes(q));
  list.replaceChildren();
  if (!shown.length) {
    list.appendChild(el("li", "empty", state.files.length ? `nothing matches “${q}”` : "no files"));
    return;
  }
  for (const f of shown.slice(0, 200)) {
    const li = el("li", "file");
    li.setAttribute("aria-selected", String(state.file === f.filename));
    li.tabIndex = 0;
    li.appendChild(el("span", "fname", f.filename));
    li.appendChild(
      el("span", "meta", [fmtBytes(f.size), f.slicer, fmtAge(f.modified), fmtMinutes(f.estimated_time)].filter(Boolean).join(" · "))
    );
    const pick = () => {
      state.file = f.filename;
      // A file picked by hand carries no job context; saying so is better than
      // pretending the last selected print still applies.
      if (state.source && state.source.filename !== f.filename) state.source = null;
      drawFiles();
      drawPrints();
      sync();
    };
    li.addEventListener("click", pick);
    li.addEventListener("keydown", (ev) => {
      if (ev.key === "Enter" || ev.key === " ") {
        ev.preventDefault();
        pick();
      }
    });
    list.appendChild(li);
  }
}

$("file-search").addEventListener("input", drawFiles);
$("refresh").addEventListener("click", () => {
  loadFiles();
  loadHistory();
  refreshHealth();
});

// ---------------------------------------------------------------------------
// photos
// ---------------------------------------------------------------------------

function addFiles(fileList) {
  const limit = state.cfg ? state.cfg.limits.max_images : 6;
  const maxBytes = state.cfg ? state.cfg.limits.max_image_bytes : 8 * 1024 * 1024;
  for (const file of fileList) {
    if (!/^image\//.test(file.type)) {
      status(`${file.name}: not an image, skipped`, true);
      continue;
    }
    if (file.size > maxBytes) {
      status(`${file.name}: ${(file.size / 1048576).toFixed(1)} MiB, over the limit`, true);
      continue;
    }
    if (state.images.length >= limit) {
      status(`${limit} photos is the limit`, true);
      break;
    }
    const reader = new FileReader();
    reader.onload = () => {
      const url = String(reader.result);
      const comma = url.indexOf(",");
      state.images.push({
        name: file.name,
        media_type: url.slice(5, url.indexOf(";")) || "image/jpeg",
        data: url.slice(comma + 1),
      });
      drawThumbs();
      sync();
    };
    reader.readAsDataURL(file);
  }
}

function drawThumbs() {
  const ul = $("thumbs");
  ul.replaceChildren();
  state.images.forEach((img, i) => {
    const li = el("li", "thumb");
    const im = el("img");
    im.src = `data:${img.media_type};base64,${img.data}`;
    im.alt = img.name;
    li.appendChild(im);
    const rm = el("button", null, "×");
    rm.type = "button";
    rm.title = `drop ${img.name}`;
    rm.setAttribute("aria-label", `remove ${img.name}`);
    rm.addEventListener("click", () => {
      state.images.splice(i, 1);
      drawThumbs();
      sync();
    });
    li.appendChild(rm);
    li.appendChild(el("span", "tname", img.name));
    ul.appendChild(li);
  });
  $("drop-text").textContent = state.images.length
    ? `${state.images.length} photo(s) — add more if you want`
    : "drop photos here, or tap to choose";
}

// ---------------------------------------------------------------------------
// run a diagnosis
// ---------------------------------------------------------------------------

function sync() {
  $("diagnose").disabled = state.busy || !state.printer || !state.file;
  const p = currentPrinter();
  if (!state.file && p && !$("status").textContent) status("pick a print");
  const hint = $("status");
  if (!state.busy && state.source && !hint.textContent) {
    hint.textContent = `${state.source.status} · ${fmtMinutes(state.source.print_duration)}`;
  }
}

let ticker = null;
function status(text, isError) {
  const s = $("status");
  s.textContent = text || "";
  s.classList.toggle("err", Boolean(isError));
  s.classList.toggle("ok", !isError && Boolean(text));
}

function startTicker(verb) {
  const t0 = Date.now();
  stopTicker();
  ticker = setInterval(() => status(`${verb}… ${((Date.now() - t0) / 1000).toFixed(0)}s`), 500);
}

function stopTicker() {
  if (ticker) clearInterval(ticker);
  ticker = null;
}

async function diagnose() {
  if (state.busy || !state.file) return;
  state.busy = true;
  sync();
  const samples = state.cfg.llm.samples;
  startTicker(samples > 1 ? `asking ${state.cfg.llm.model} ${samples}×` : "asking the model");
  try {
    const report = await api("/api/diagnose", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        printer: state.printer,
        filename: state.file,
        notes: $("notes").value || null,
        images: state.images,
        source:
          state.source && state.source.filename === state.file ? state.source : null,
      }),
    });
    stopTicker();
    render(report);
    status(`done in ${report.model_seconds}s`);
  } catch (e) {
    stopTicker();
    status("", false);
    setResult(el("p", "summary", e.message));
  } finally {
    state.busy = false;
    sync();
  }
}

// ---------------------------------------------------------------------------
// render the answer
// ---------------------------------------------------------------------------

function setResult(node) {
  const box = $("result");
  box.replaceChildren();
  box.appendChild(typeof node === "string" ? el("p", "summary", node) : node);
}

const badge = (text, cls) => el("span", `badge ${cls || ""}`.trim(), text);

function render(r) {
  const d = r.diagnosis;
  const out = el("div");

  const badges = el("div", "badges");
  const a = d.agreement || {};
  if (a.usable === 1) badges.appendChild(badge("1 sample — no agreement measured", "warn"));
  else if (a.usable > 1 && a.fraction >= 0.999)
    badges.appendChild(badge(`${a.votes}/${a.usable} agree: ${a.primary}`, "good"));
  else if (a.usable > 1)
    badges.appendChild(badge(`${a.votes}/${a.usable} agree on ${a.primary}`, "warn"));
  if (r.file) badges.appendChild(badge(shortName(r.file)));
  if (r.diagnosis.causes && r.diagnosis.causes.length)
    badges.appendChild(badge(r.diagnosis.causes[0].fault, "good"));
  badges.appendChild(badge(`${r.model} · ${r.model_seconds}s`));
  badges.appendChild(badge(`${(r.evidence && r.evidence.image_count) || 0} photo(s)`));
  out.appendChild(badges);

  out.appendChild(el("p", "summary", d.summary || "(no summary)"));

  if (d.changes && d.changes.length) {
    out.appendChild(el("h3", null, "Change in OrcaSlicer — one at a time, in this order"));
    const ol = el("ol", "changes");
    d.changes.forEach((c, i) => {
      const li = el("li", `change${i === 0 ? " first" : ""}`);
      const head = el("div", "head");
      head.appendChild(el("span", "setting", c.label));
      head.appendChild(el("span", "delta", delta(c)));
      head.appendChild(
        el("span", "conf", `${Math.round((c.confidence || 0) * 100)}% · ${c.support} sample(s)`)
      );
      li.appendChild(head);
      li.appendChild(el("div", "where", c.path));
      if (c.why) li.appendChild(el("div", "why", c.why));
      if (c.clamped_from !== null && c.clamped_from !== undefined) {
        li.appendChild(el("div", "note", `clamped from ${c.clamped_from}: outside the sane envelope`));
      }
      if (c.scope_note) li.appendChild(el("div", "where", c.scope_note));
      if (c.runtime_script) li.appendChild(el("div", "script", `test now, no re-slice:  ${c.runtime_script}`));
      ol.appendChild(li);
    });
    out.appendChild(ol);
  }

  if (d.causes && d.causes.length) {
    out.appendChild(el("h3", null, "What it thinks is wrong"));
    const ul = el("ul", "plain");
    for (const c of d.causes.slice(0, 5)) {
      const li = el("li");
      li.appendChild(
        el("span", null, `${c.fault}${c.param ? ` → ${c.param}` : ""} (${Math.round((c.confidence || 0) * 100)}%)`)
      );
      if (c.evidence) li.appendChild(el("div", "where", `— ${c.evidence}`));
      ul.appendChild(li);
    }
    out.appendChild(ul);
  }

  if (r.recommended_tests && r.recommended_tests.length) {
    out.appendChild(el("h3", null, "The print that settles it"));
    const box = el("div", "tests");
    for (const t of r.recommended_tests) {
      const one = el("div", "t");
      one.appendChild(
        el("div", "setting", `${t.id} — measures ${t.metric} in ${Math.round(t.minutes)} min`)
      );
      if (t.why) one.appendChild(el("div", "why", t.why));
      if (t.separates && t.separates.length)
        one.appendChild(el("div", "where", `separates: ${t.separates.join(", ")}`));
      if (t.generate) one.appendChild(el("code", null, t.generate));
      if (t.runtime_scripts) one.appendChild(el("div", "script", t.runtime_scripts));
      box.appendChild(one);
    }
    out.appendChild(box);
  }

  if ((d.cannot_tell_apart || []).length || (d.measurements_needed || []).length) {
    out.appendChild(el("h3", null, "What this evidence cannot tell you"));
    const ul = el("ul", "plain");
    for (const x of d.cannot_tell_apart || []) ul.appendChild(el("li", null, `cannot separate: ${x}`));
    for (const x of d.measurements_needed || []) ul.appendChild(el("li", null, `measure: ${x}`));
    out.appendChild(ul);
  }

  if (d.rejected && d.rejected.length) {
    out.appendChild(el("h3", null, "Suggested but not usable"));
    const ul = el("ul", "plain rejected");
    for (const x of d.rejected) ul.appendChild(el("li", null, `${x.setting} — ${x.reason}`));
    out.appendChild(ul);
  }

  if (r.warnings && r.warnings.length) {
    out.appendChild(el("h3", null, "Warnings"));
    const ul = el("ul", "plain");
    for (const w of r.warnings) ul.appendChild(el("li", null, w));
    out.appendChild(ul);
  }

  const details = el("details");
  details.appendChild(el("summary", null, "evidence the model was given · copy summary · raw JSON"));
  const copy = el("button", "ghost", "copy summary text");
  copy.type = "button";
  copy.style.marginTop = "10px";
  copy.addEventListener("click", async () => {
    try {
      await navigator.clipboard.writeText(r.text || d.summary || "");
      copy.textContent = "copied";
    } catch {
      copy.textContent = "copy failed";
    }
    setTimeout(() => (copy.textContent = "copy summary text"), 1500);
  });
  details.appendChild(copy);
  details.appendChild(el("pre", null, JSON.stringify(r.evidence, null, 2)));
  out.appendChild(details);

  setResult(out);
  if (window.innerWidth < 1000) $("result").scrollIntoView({ block: "start" });
}

function delta(c) {
  const to = c.value !== null && c.value !== undefined ? c.value : c.value_text;
  const from = c.current && c.current !== "unknown" ? `${c.current} → ` : "";
  const unit = c.unit ? ` ${c.unit}` : "";
  if (to === null || to === undefined) return c.direction || "set";
  return `${from}${to}${unit}`;
}

// ---------------------------------------------------------------------------
// settings view
// ---------------------------------------------------------------------------

function showView(which) {
  state.view = which;
  $("view-diagnose").hidden = which !== "diagnose";
  $("view-settings").hidden = which !== "settings";
  $("nav-settings").setAttribute("aria-pressed", String(which === "settings"));
  $("nav-settings").textContent = which === "settings" ? "back to diagnosing" : "settings";
  if (which === "settings") loadSettings();
}

async function loadSettings() {
  try {
    const s = await api("/api/settings");
    state.draft = s;
    state.draftPrinters = (s.printers || []).map((p) => ({ ...p, existing: true }));
    state.keyTouched = false;
    $("s-base").value = s.llm.base_url || "";
    $("s-model").value = s.llm.model || "";
    $("s-samples").value = s.llm.samples;
    $("s-temp").value = s.llm.temperature;
    $("s-timeout").value = s.llm.timeout_secs;
    $("s-images").checked = Boolean(s.llm.send_images);
    $("s-schema").checked = Boolean(s.llm.json_schema);
    $("s-notes").value = s.llm.notes || "";
    $("s-key").value = "";
    $("s-key").placeholder = s.llm.api_key_set ? "•••••• configured — type to replace" : "none set";
    $("s-key-state").textContent = s.llm.api_key_set ? "key stored on the server" : "no key";
    $("s-key-state").className = `badge ${s.llm.api_key_set ? "good" : ""}`;
    $("s-overlay").textContent = s.overlay_path || "data/settings.json";
    renderEndpoint();
    renderPrinterRows();
    renderProvenance(s.provenance);
    msg("");
  } catch (e) {
    msg(`could not read settings: ${e.message}`, true);
  }
}

function renderEndpoint() {
  const base = $("s-base").value.trim().replace(/\/+$/, "");
  let url = "—";
  if (base) {
    url = base.endsWith("/responses")
      ? base
      : base.endsWith("/v1")
        ? `${base}/responses`
        : `${base}/v1/responses`;
  }
  $("s-endpoint").textContent = url;
}

function renderProvenance(prov) {
  const box = $("s-provenance");
  box.replaceChildren();
  for (const [path, src] of Object.entries(prov || {})) {
    if (src === "default") continue;
    box.appendChild(badge(`${path}: ${src}`, src === "saved in settings" ? "good" : ""));
  }
  if (!box.children.length) box.appendChild(badge("everything at its default", "warn"));
}

function renderPrinterRows() {
  const host = $("s-printers");
  host.replaceChildren();
  const tpl = $("tpl-printer-row");
  state.draftPrinters.forEach((p, index) => {
    const row = tpl.content.firstElementChild.cloneNode(true);
    row.querySelector(".p-name").value = p.name || "";
    row.querySelector(".p-label").value = p.label || "";
    row.querySelector(".p-url").value = p.url || "";
    row.querySelector(".p-nozzle").value = p.nozzle_mm ?? 0.4;
    row.querySelector(".p-layer").value = p.layer_height_mm ?? 0.2;
    row.querySelector(".p-ceiling").value = p.ceiling_measured ? p.ceiling_mm3_s : "";
    row.querySelector(".p-root").value = p.gcodes_root || "";
    row.querySelector(".p-start").checked = Boolean(p.allow_print_start);
    row.querySelector(".p-key").placeholder = p.api_key_set ? "•••••• unchanged" : "none";
    if (!p.ceiling_measured && p.ceiling_mm3_s) {
      row.querySelector(".p-ceiling").placeholder = `assumed ${p.ceiling_mm3_s}`;
    }
    row
      .querySelector(".p-del")
      .addEventListener("click", () => {
        state.draftPrinters.splice(index, 1);
        renderPrinterRows();
        msg("printer removed — save to apply", false);
      });
    row.querySelector(".p-test").addEventListener("click", async (ev) => {
      const btn = ev.currentTarget;
      const out = row.querySelector(".p-result");
      btn.disabled = true;
      out.textContent = "testing…";
      out.className = "status p-result";
      try {
        const body = await api("/api/settings/test/printer", {
          method: "POST",
          headers: { "content-type": "application/json" },
          body: JSON.stringify({
            url: row.querySelector(".p-url").value,
            api_key: row.querySelector(".p-key").value || null,
          }),
        });
        const ok = Boolean(body.ok);
        out.textContent = ok
          ? `klipper ${body.klippy_state}, ${body.gcode_files} gcode file(s)`
          : body.problem || "unreachable";
        out.classList.add(ok ? "ok" : "err");
      } catch (e) {
        out.textContent = e.message;
        out.classList.add("err");
      } finally {
        btn.disabled = false;
      }
    });
    host.appendChild(row);
  });
  if (!state.draftPrinters.length) {
    host.appendChild(el("p", "hint", "No printers. Add at least one — the service needs something to read."));
  }
}

function collectPrinters() {
  return [...$("s-printers").querySelectorAll(".prow")].map((row) => {
    const val = (sel) => row.querySelector(sel).value.trim();
    const p = {
      name: val(".p-name"),
      label: val(".p-label") || null,
      url: val(".p-url"),
      gcodes_root: val(".p-root"),
      nozzle_mm: Number(val(".p-nozzle")) || 0.4,
      layer_height_mm: Number(val(".p-layer")) || 0.2,
      filament_diameter_mm: 1.75,
      flow_ceiling_curve: [],
      api_key_env: null,
      allow_print_start: row.querySelector(".p-start").checked,
    };
    const ceiling = val(".p-ceiling");
    p.max_volumetric_speed_mm3_s = ceiling ? Number(ceiling) : null;
    const key = row.querySelector(".p-key").value;
    if (key) p.api_key = key;
    return p;
  });
}

function msg(text, isError) {
  const m = $("s-msg");
  m.textContent = text || "";
  m.className = `status ${isError ? "err" : "ok"}`;
}

async function saveSettings() {
  const patch = {
    printers: collectPrinters(),
    llm: {
      base_url: $("s-base").value.trim(),
      model: $("s-model").value.trim(),
      samples: Number($("s-samples").value) || 3,
      temperature: Number($("s-temp").value),
      timeout_secs: Number($("s-timeout").value) || 180,
      send_images: $("s-images").checked,
      json_schema: $("s-schema").checked,
      notes: $("s-notes").value.trim() || "",
    },
  };
  const key = $("s-key").value;
  if (state.keyTouched) patch.llm.api_key = key;
  msg("saving…");
  try {
    const s = await api("/api/settings", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(patch),
    });
    state.draft = s;
    state.keyTouched = false;
    $("s-key").value = "";
    await boot();
    renderProvenance(s.provenance);
    $("s-key-state").textContent = s.llm.api_key_set ? "key stored on the server" : "no key";
    msg("saved — in force now, no restart needed", false);
    refreshHealth();
  } catch (e) {
    msg(e.message, true);
  }
}

$("nav-settings").addEventListener("click", () =>
  showView(state.view === "settings" ? "diagnose" : "settings")
);
$("s-add-printer").addEventListener("click", () => {
  state.draftPrinters.push({
    name: `printer-${state.draftPrinters.length + 1}`,
    label: "",
    url: "http://",
    nozzle_mm: 0.4,
    layer_height_mm: 0.2,
    ceiling_measured: false,
    gcodes_root: "",
    allow_print_start: false,
  });
  renderPrinterRows();
});
$("s-save").addEventListener("click", saveSettings);
$("s-cancel").addEventListener("click", loadSettings);
$("s-base").addEventListener("input", renderEndpoint);
$("s-key").addEventListener("input", () => {
  state.keyTouched = true;
});
$("s-key-clear").addEventListener("click", () => {
  $("s-key").value = "";
  state.keyTouched = true;
  $("s-key-state").textContent = "will be removed on save";
  $("s-key-state").className = "badge warn";
});
$("s-test-llm").addEventListener("click", async () => {
  const out = $("s-llm-result");
  out.className = "status";
  out.textContent = "asking…";
  try {
    const body = await api("/api/settings/test/llm", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        base_url: $("s-base").value.trim(),
        api_key: $("s-key").value || null,
        model: $("s-model").value.trim() || null,
      }),
    });
    if (body.ok) {
      out.textContent = `${body.count} model(s); endpoint reachable`;
      out.classList.add("ok");
    } else {
      out.textContent = body.problem || "endpoint refused";
      out.classList.add("err");
    }
    const list = el("ul", "model-list");
    for (const m of body.models || []) list.appendChild(el("li", null, m));
    const host = $("s-llm-result").parentElement;
    host.querySelectorAll(".model-list").forEach((n) => n.remove());
    if (list.children.length) host.appendChild(list);
    // Offer what the server actually has, so the id is picked from a list rather
    // than typed from memory — this is where "model not found" usually starts.
    const dl = $("s-model-list");
    dl.replaceChildren();
    for (const m of body.models || []) {
      const o = el("option", null, m);
      o.value = m;
      dl.appendChild(o);
    }
  } catch (e) {
    out.textContent = e.message;
    out.classList.add("err");
  }
});
$("s-reset").addEventListener("click", async () => {
  if (!confirm("Delete the saved settings and fall back to the config file and environment?")) return;
  try {
    const s = await api("/api/settings/reset", { method: "POST" });
    state.draft = s;
    await boot();
    await loadSettings();
    msg("reset — running on the file and environment again", false);
  } catch (e) {
    msg(e.message, true);
  }
});

// ---------------------------------------------------------------------------
// wiring
// ---------------------------------------------------------------------------

$("file-search").addEventListener("input", drawFiles);
$("diagnose").addEventListener("click", diagnose);
$("choose").addEventListener("click", () => $("picker").click());
$("picker").addEventListener("change", (ev) => {
  addFiles(ev.target.files);
  ev.target.value = "";
});
$("camera").addEventListener("change", (ev) => {
  addFiles(ev.target.files);
  ev.target.value = "";
});

const drop = $("drop");
["dragenter", "dragover"].forEach((t) =>
  drop.addEventListener(t, (ev) => {
    ev.preventDefault();
    drop.classList.add("over");
  })
);
["dragleave", "drop"].forEach((t) =>
  drop.addEventListener(t, (ev) => {
    ev.preventDefault();
    drop.classList.remove("over");
    if (t === "drop" && ev.dataTransfer) addFiles(ev.dataTransfer.files);
  })
);
// A photo pasted from a phone or a screenshot lands on the document.
document.addEventListener("paste", (ev) => {
  const files = [...((ev.clipboardData && ev.clipboardData.files) || [])];
  if (files.length && state.view === "diagnose") addFiles(files);
});
document.addEventListener("keydown", (ev) => {
  if (ev.key === "Escape") closeCombo();
});

boot();
sync();
