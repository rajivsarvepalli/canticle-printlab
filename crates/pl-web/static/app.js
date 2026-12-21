// printlab — the page's whole brain. No framework, no build step, no CDN.
// Every string that came from the model is inserted with textContent, never
// as HTML: a model that emits markup cannot make this page execute it.

const el = (tag, cls, text) => {
  const n = document.createElement(tag);
  if (cls) n.className = cls;
  if (text !== undefined && text !== null) n.textContent = String(text);
  return n;
};

const $ = (id) => document.getElementById(id);
const state = {
  cfg: null,
  printer: null,
  files: [],
  file: null,
  images: [], // {name, media_type, data (base64 payload)}
  busy: false,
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

function fmtBytes(n) {
  if (!n) return "0 B";
  const mib = n / 1048576;
  return mib >= 1 ? `${mib.toFixed(1)} MiB` : `${(n / 1024).toFixed(0)} KiB`;
}

function fmtAge(seconds) {
  if (!seconds) return "";
  const days = (Date.now() / 1000 - seconds) / 86400;
  if (days < 1) return `${Math.max(0, Math.round(days * 24))}h ago`;
  if (days < 30) return `${Math.round(days)}d ago`;
  return new Date(seconds * 1000).toLocaleDateString();
}

function fmtMinutes(s) {
  if (!s) return "";
  const h = Math.floor(s / 3600);
  const m = Math.round((s % 3600) / 60);
  return h ? `${h}h${String(m).padStart(2, "0")}m` : `${m}m`;
}

// ---------------------------------------------------------------------------
// startup
// ---------------------------------------------------------------------------

async function boot() {
  try {
    state.cfg = await api("/api/config");
  } catch (e) {
    setResult(`<unreachable> ${e.message}`);
    return;
  }
  const llm = state.cfg.llm;
  $("model").textContent = llm.model;
  $("model").title = `${llm.responses_url}\nsamples ${llm.samples} @ T${llm.temperature}, images ${llm.send_images ? "on" : "off"}`;
  $("record-note").textContent = state.cfg.recording
    ? `runs are appended to ${state.cfg.recording}`
    : "runs are not recorded";

  if (!state.cfg.printers.length) {
    $("printers").appendChild(
      el("span", "chip", "no printers configured — set PRINTLAB_PRINTERS or edit the config file")
    );
    $("files").replaceChildren(el("li", "empty", "add a printer to begin"));
    return;
  }
  renderPrinters();
  selectPrinter(state.cfg.printers[0].name);
  refreshHealth();
}

function renderPrinters() {
  const nav = $("printers");
  nav.replaceChildren();
  for (const p of state.cfg.printers) {
    const b = el("button", "pill");
    b.type = "button";
    b.dataset.name = p.name;
    b.setAttribute("aria-pressed", String(p.name === state.printer));
    b.appendChild(el("span", "dot unknown"));
    b.appendChild(el("span", null, p.label));
    b.appendChild(
      el("small", null, `${p.nozzle_mm}mm · ${p.ceiling_measured ? "" : "~"}${p.ceiling_mm3_s}mm³/s`)
    );
    b.title = `${p.url}\nmelt ceiling ${p.ceiling_measured ? "measured" : "ASSUMED"}${p.allow_print_start ? "\nprint-start enabled" : ""}`;
    b.addEventListener("click", () => selectPrinter(p.name));
    nav.appendChild(b);
  }
}

async function refreshHealth() {
  try {
    const list = await api("/api/printers");
    for (const h of list) {
      const pill = document.querySelector(`.pill[data-name="${CSS.escape(h.name)}"]`);
      if (!pill) continue;
      const dot = pill.querySelector(".dot");
      dot.className = `dot ${h.ok ? "ok" : h.moonraker ? "unknown" : "bad"}`;
      dot.title = h.problem || (h.ok ? "ready" : h.klippy_state);
    }
  } catch {
    /* health is decoration; the dots stay grey if it fails */
  }
}

function selectPrinter(name) {
  state.printer = name;
  state.file = null;
  for (const b of document.querySelectorAll(".pill")) {
    b.setAttribute("aria-pressed", String(b.dataset.name === name));
  }
  loadFiles();
  sync();
}

async function loadFiles() {
  const list = $("files");
  list.replaceChildren(el("li", "empty", "reading the printer's gcodes/…"));
  try {
    const body = await api(`/api/printers/${encodeURIComponent(state.printer)}/files`);
    state.files = body.files || [];
    if (!state.files.length) {
      list.replaceChildren(
        el("li", "empty", "no G-code found on this printer (or it is unreachable)")
      );
      return;
    }
    drawFiles();
  } catch (e) {
    list.replaceChildren(el("li", "empty", `could not list files: ${e.message}`));
  }
}

function drawFiles() {
  const q = $("file-search").value.trim().toLowerCase();
  const list = $("files");
  const shown = state.files.filter((f) => !q || f.filename.toLowerCase().includes(q));
  list.replaceChildren();
  if (!shown.length) {
    list.replaceChildren(el("li", "empty", `nothing matches “${q}”`));
    return;
  }
  for (const f of shown) {
    const li = el("li", "file");
    li.setAttribute("aria-selected", String(state.file === f.filename));
    li.tabIndex = 0;
    li.appendChild(el("span", "fname", f.filename));
    const bits = [fmtBytes(f.size), f.slicer, fmtAge(f.modified), fmtMinutes(f.estimated_time)].filter(
      Boolean
    );
    li.appendChild(el("span", "meta", bits.join(" · ")));
    const pick = () => {
      state.file = f.filename;
      drawFiles();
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
      status(`only ${limit} photos per run`, true);
      break;
    }
    const reader = new FileReader();
    reader.onload = () => {
      const url = String(reader.result);
      const comma = url.indexOf(",");
      state.images.push({
        name: file.name,
        media_type: (url.slice(5, url.indexOf(";")) || "image/jpeg"),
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
    ? `${state.images.length} photo(s) — more if you want them`
    : "drop photos here, or click to choose";
}

// ---------------------------------------------------------------------------
// run
// ---------------------------------------------------------------------------

function sync() {
  $("diagnose").disabled = state.busy || !state.printer || !state.file;
  if (!state.file && state.printer && !$("status").textContent) {
    status("pick a file");
  }
}

let ticker = null;
function status(text, isError) {
  const s = $("status");
  s.textContent = text || "";
  s.classList.toggle("err", Boolean(isError));
}

function startTicker(verb) {
  const t0 = Date.now();
  stopTicker();
  ticker = setInterval(() => {
    const secs = ((Date.now() - t0) / 1000).toFixed(0);
    status(`${verb}… ${secs}s`);
  }, 500);
}

function stopTicker() {
  if (ticker) clearInterval(ticker);
  ticker = null;
}

async function diagnose() {
  if (state.busy) return;
  state.busy = true;
  sync();
  const samples = state.cfg.llm.samples;
  startTicker(samples > 1 ? `asking ${state.cfg.llm.model} ${samples} times` : "asking the model");
  try {
    const report = await api("/api/diagnose", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        printer: state.printer,
        filename: state.file,
        notes: $("notes").value || null,
        images: state.images,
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
// rendering the answer
// ---------------------------------------------------------------------------

function setResult(node) {
  const box = $("result");
  box.replaceChildren();
  box.appendChild(typeof node === "string" ? el("p", "summary", node) : node);
}

function badge(text, cls) {
  const b = el("span", `badge ${cls || ""}`.trim(), text);
  return b;
}

function render(r) {
  const d = r.diagnosis;
  const out = el("div");

  const badges = el("div", "badges");
  const a = d.agreement || {};
  if (a.usable === 1) badges.appendChild(badge("1 sample — no agreement measured", "warn"));
  else if (a.fraction >= 0.999)
    badges.appendChild(badge(`${a.votes}/${a.usable} samples agree: ${a.primary}`, "good"));
  else if (a.usable > 1)
    badges.appendChild(badge(`${a.votes}/${a.usable} agree on ${a.primary}`, "warn"));
  if (a.per_sample && a.per_sample.length > 1)
    badges.appendChild(badge(`per sample: ${a.per_sample.join(", ")}`));
  badges.appendChild(badge(`${r.model} · ${r.model_seconds}s`));
  badges.appendChild(badge(`${(r.evidence && r.evidence.image_count) || 0} photo(s)`));
  out.appendChild(badges);

  out.appendChild(el("p", "summary", d.summary || "(no summary)"));

  // The change list is the reason the page exists; put it above the theories.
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
        li.appendChild(
          el("div", "note", `value clamped from ${c.clamped_from}: outside the sane envelope`)
        );
      }
      if (c.scope_note) li.appendChild(el("div", "where", c.scope_note));
      if (c.runtime_script) {
        li.appendChild(el("div", "script", `test now, no re-slice:  ${c.runtime_script}`));
      }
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
        el(
          "span",
          null,
          `${c.fault}${c.param ? ` → ${c.param}` : ""} (${Math.round((c.confidence || 0) * 100)}%)`
        )
      );
      if (c.evidence) li.appendChild(el("span", "where", `— ${c.evidence}`));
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

  const ambiguity = [...(d.cannot_tell_apart || []), ...(d.measurements_needed || [])];
  if (ambiguity.length) {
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
  details.appendChild(el("summary", null, "evidence the model was given · copy the summary · raw JSON"));
  const copy = el("button", "ghost", "copy summary text");
  copy.type = "button";
  copy.style.marginTop = "10px";
  copy.addEventListener("click", () => {
    navigator.clipboard.writeText(r.text || d.summary || "");
    copy.textContent = "copied";
    setTimeout(() => (copy.textContent = "copy summary text"), 1500);
  });
  details.appendChild(copy);
  details.appendChild(el("pre", null, JSON.stringify(r.evidence, null, 2)));
  out.appendChild(details);

  setResult(out);
}

function delta(c) {
  const to = c.value !== null && c.value !== undefined ? c.value : c.value_text;
  const from = c.current && c.current !== "unknown" ? `${c.current} → ` : "";
  const unit = c.unit ? ` ${c.unit}` : "";
  if (to === null || to === undefined) return c.direction || "set";
  return `${from}${to}${unit}`;
}

// ---------------------------------------------------------------------------
// wiring
// ---------------------------------------------------------------------------

$("file-search").addEventListener("input", drawFiles);
$("refresh").addEventListener("click", () => {
  loadFiles();
  refreshHealth();
});
$("diagnose").addEventListener("click", diagnose);
$("picker").addEventListener("change", (ev) => {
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
    if (t === "drop") addFiles(ev.dataTransfer.files);
  })
);
// Paste from a phone or a screenshot lands on the document, not the drop zone.
document.addEventListener("paste", (ev) => {
  const files = [...(ev.clipboardData?.files || [])];
  if (files.length) addFiles(files);
});

boot();
sync();
