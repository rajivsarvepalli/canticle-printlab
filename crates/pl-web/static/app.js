// printlab: the page's script. No framework, no build step, and nothing is
// fetched from anywhere but this service.
//
// Six views behind hash routes, so the back button works and a report has an
// address that can be kept:
//
//   #/              the form: which print, photos, what you noticed
//   #/run/<job>     a diagnosis in progress
//   #/report/<id>   one report
//   #/reports       the recent ones
//   #/method        the rules a report follows
//   #/settings      the model endpoint and the printers
//
// Three rules hold everywhere in this file:
//
// 1. Words from a model or a printer are data. They go in with textContent and
//    never as HTML, so a filename or a verdict that contains markup is shown,
//    not run.
// 2. No style attributes. The service's Content-Security-Policy forbids them;
//    a width that comes from data is set through the element's style object.
// 3. A diagnosis is started as a job and asked about until it is done. A phone
//    locks its screen long before a model answers, and a request that was
//    waiting does not survive that. The one-request route, api/diagnose, is
//    the fallback for a service too old to have jobs.

"use strict";

const $ = (id) => document.getElementById(id);

/** Make an element. `props` are attributes, except `class` and `text`. */
function h(tag, props, ...kids) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(props || {})) {
    if (value === null || value === undefined || value === false) continue;
    if (key === "class") node.className = value;
    else if (key === "text") node.textContent = String(value);
    else node.setAttribute(key, value === true ? "" : String(value));
  }
  for (const kid of kids.flat()) {
    if (kid === null || kid === undefined || kid === false) continue;
    node.append(kid instanceof Node ? kid : document.createTextNode(String(kid)));
  }
  return node;
}

// ---------------------------------------------------------------------------
// talking to the service
// ---------------------------------------------------------------------------

class ApiError extends Error {
  constructor(message, status) {
    super(message);
    this.status = status;
  }
}

const UNREACHABLE = "Cannot reach the service. Check that this device is on the same network as it.";

async function api(path, opts) {
  let res;
  try {
    res = await fetch(path, opts);
  } catch {
    throw new ApiError(UNREACHABLE, 0);
  }
  const text = await res.text();
  let body;
  try {
    body = text ? JSON.parse(text) : {};
  } catch {
    body = { error: text.slice(0, 300) };
  }
  if (!res.ok) throw new ApiError(body.error || `${res.status} ${res.statusText}`, res.status);
  return body;
}

const postJson = (path, body) =>
  api(path, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });

// Storage can be switched off (private windows, locked-down browsers). The page
// then forgets across reloads and otherwise works.
const store = {
  get(area, key) {
    try {
      return window[area].getItem(key);
    } catch {
      return null;
    }
  },
  set(area, key, value) {
    try {
      if (value === null || value === "") window[area].removeItem(key);
      else window[area].setItem(key, value);
    } catch {
      /* nothing to do: see above */
    }
  },
};

const KEY_PRINTER = "printlab.printer";
const KEY_JOB = "printlab.job";
const KEY_NOTES = "printlab.notes";

// ---------------------------------------------------------------------------
// words and numbers
// ---------------------------------------------------------------------------

/** A number as it is typed into a slicer: a dot, no grouping, no trailing zeros. */
function trimNum(value, digits = 3) {
  const n = Number(value);
  if (!Number.isFinite(n)) return String(value);
  const f = 10 ** digits;
  return String(Math.round(n * f) / f);
}

function fmtDuration(seconds) {
  const s = Math.round(Number(seconds) || 0);
  if (s <= 0) return "";
  if (s < 60) return `${s} s`;
  const m = Math.round(s / 60);
  if (m < 60) return `${m} min`;
  const hours = Math.floor(m / 60);
  return m % 60 ? `${hours} h ${m % 60} min` : `${hours} h`;
}

const fmtMinutes = (minutes) => fmtDuration(Number(minutes) * 60);

function fmtClock(seconds) {
  const s = Math.max(0, Math.floor(seconds));
  return `${Math.floor(s / 60)}:${String(s % 60).padStart(2, "0")}`;
}

function fmtAge(epochSeconds) {
  if (!epochSeconds) return "";
  const mins = (Date.now() / 1000 - epochSeconds) / 60;
  if (mins < 1) return "just now";
  if (mins < 60) return `${Math.round(mins)} min ago`;
  if (mins < 60 * 24) return `${Math.round(mins / 60)} h ago`;
  if (mins < 60 * 48) return "yesterday";
  if (mins < 60 * 24 * 14) return `${Math.round(mins / 1440)} days ago`;
  return new Date(epochSeconds * 1000).toLocaleDateString(undefined, {
    day: "numeric",
    month: "short",
    year: "numeric",
  });
}

function fmtWhen(iso) {
  const d = new Date(iso);
  if (!iso || Number.isNaN(d.getTime())) return "";
  const time = d.toLocaleTimeString(undefined, { hour: "numeric", minute: "2-digit" });
  if (d.toDateString() === new Date().toDateString()) return `today ${time}`;
  return `${d.toLocaleDateString(undefined, { day: "numeric", month: "short" })} ${time}`;
}

function fmtBytes(n) {
  if (!n) return "";
  if (n >= 1048576) return `${trimNum(n / 1048576, 1)} MB`;
  return `${Math.max(1, Math.round(n / 1024))} KB`;
}

function fmtLength(mm) {
  const v = Number(mm) || 0;
  if (v >= 1000) return `${trimNum(v / 1000, v >= 10000 ? 1 : 2)} m`;
  return `${trimNum(v, v >= 10 ? 0 : 1)} mm`;
}

const fmtPercent = (fraction) => {
  const p = (Number(fraction) || 0) * 100;
  return `${trimNum(p, p < 10 ? 1 : 0)}%`;
};

const plural = (n, one, many) => `${n} ${n === 1 ? one : many || `${one}s`}`;

/** `under_extrusion` as words. */
const words = (id) => String(id || "").replace(/_/g, " ").trim();

function sentenceCase(text) {
  const t = String(text || "").trim();
  return t ? t[0].toUpperCase() + t.slice(1) : t;
}

const shortName = (path) => String(path || "").split("/").pop();

/** Only what is safe as a class name. */
const cssToken = (text) => String(text || "").toLowerCase().replace(/[^a-z_]/g, "");

// ---------------------------------------------------------------------------
// small pieces of interface used by every view
// ---------------------------------------------------------------------------

function toast(text) {
  const node = h("div", { class: "toast", text });
  $("toasts").append(node);
  setTimeout(() => node.remove(), 2800);
}

/** Copy text. The clipboard API needs https, and this page is usually plain
 *  http on a home network, so the old way is kept as the fallback. */
async function copyText(text) {
  try {
    if (navigator.clipboard && window.isSecureContext) {
      await navigator.clipboard.writeText(text);
      return true;
    }
  } catch {
    /* fall through to the old way */
  }
  const area = h("textarea", { class: "visually-hidden", readonly: true, "aria-hidden": "true", tabindex: "-1" });
  area.value = text;
  document.body.append(area);
  // iOS selects nothing in a read-only field with select() alone.
  area.select();
  area.setSelectionRange(0, text.length);
  let ok = false;
  try {
    ok = document.execCommand("copy");
  } catch {
    ok = false;
  }
  area.remove();
  return ok;
}

/** A button that copies `text`. `onFail` is called when the browser would
 *  not copy, to put the text where it can be selected by hand. */
function copyButton(text, label, onFail) {
  const btn = h("button", { type: "button", class: "btn small", text: label || "Copy" });
  btn.addEventListener("click", async () => {
    if (await copyText(text)) {
      toast("Copied");
    } else if (onFail) {
      onFail();
    } else {
      toast("Could not copy. Select the line and copy it by hand.");
    }
  });
  return btn;
}

/** A line of G-code or a command, with a button to copy it. */
function codeLine(text, label) {
  return h("div", { class: "codeline" }, h("code", { text }), copyButton(text, label));
}

function skeletons(n) {
  return Array.from({ length: n }, () => h("div", { class: "skeleton", "aria-hidden": "true" }));
}

function problemBox(message, retry) {
  const box = h("div", { class: "empty", role: "alert" }, h("p", { text: sentenceCase(message) }));
  if (retry) {
    const again = h("button", { type: "button", class: "btn small", text: "Try again" });
    again.addEventListener("click", retry);
    box.append(again);
  }
  return box;
}

/** Ask before something that cannot be undone. Resolves to true or false. */
function confirmAsk({ title, text, yes }) {
  const dialog = $("confirm-dialog");
  $("confirm-title").textContent = title;
  $("confirm-text").textContent = text;
  $("confirm-yes").textContent = yes;
  return new Promise((resolve) => {
    const done = (answer) => {
      $("confirm-yes").removeEventListener("click", onYes);
      $("confirm-no").removeEventListener("click", onNo);
      dialog.removeEventListener("close", onClose);
      if (dialog.open) dialog.close();
      resolve(answer);
    };
    const onYes = () => done(true);
    const onNo = () => done(false);
    const onClose = () => done(false);
    $("confirm-yes").addEventListener("click", onYes);
    $("confirm-no").addEventListener("click", onNo);
    dialog.addEventListener("close", onClose);
    openDialog(dialog);
  });
}

function openDialog(dialog) {
  if (typeof dialog.showModal === "function") dialog.showModal();
  else dialog.setAttribute("open", "");
}

/** Close a sheet when the dimmed area around it is tapped. */
function closeOnBackdrop(dialog) {
  dialog.addEventListener("click", (ev) => {
    if (ev.target !== dialog) return;
    const box = dialog.getBoundingClientRect();
    const inside =
      ev.clientX >= box.left && ev.clientX <= box.right && ev.clientY >= box.top && ev.clientY <= box.bottom;
    if (!inside) dialog.close();
  });
}

// ---------------------------------------------------------------------------
// state
// ---------------------------------------------------------------------------

const state = {
  cfg: null,
  offline: false,
  route: { view: "compose" },
  health: {},
  printer: null,
  pick: null, // { filename, job } where job is the history entry, when there is one
  prints: { list: [], total: 0, more: false, query: "", searched: null, loading: false, error: null, at: 0, token: 0 },
  files: { list: null, loading: false, error: null, token: 0 },
  photos: [],
  photoProblems: [],
  preparing: false,
  sending: false,
  composeError: "",
  lastRequest: null,
  // Goes up with every change to the form. A finished run clears the form only
  // if it is still the one that was sent: a new draft started while waiting
  // is kept.
  draft: 0,
  sentDraft: new Map(), // job id -> state.draft when it was sent
  direct: null, // a diagnosis running on the one-request route
  reports: new Map(),
  // The list of reports as it was last drawn, kept so that coming back from a
  // report is coming back to the same place in it.
  list: {
    rows: [],
    total: 0,
    all: 0,
    printers: [],
    recording: null,
    more: false,
    q: "",
    printer: null, // null is every printer; "" is the reports made without one
    token: 0,
    loading: false,
    error: null,
    drawn: false,
    stale: true,
    scroll: 0,
    picking: false,
    picked: new Set(),
  },
  run: { token: 0, timer: null, tick: null },
  settings: { loaded: false, dirty: false, keyAction: "keep", data: null },
};

// A phone shows the plan and folds the detail; a wider screen has room for it.
const WIDE = window.matchMedia("(min-width: 760px)");

const modelSet = (cfg) => Boolean(cfg && cfg.llm && cfg.llm.base_url && cfg.llm.model);
const printerByName = (name) => ((state.cfg && state.cfg.printers) || []).find((p) => p.name === name) || null;

// ---------------------------------------------------------------------------
// routes
// ---------------------------------------------------------------------------

const TITLES = {
  compose: "Diagnose",
  run: "Working",
  report: "Report",
  reports: "Reports",
  method: "Method",
  settings: "Settings",
};

// Which tab is lit for each view: a run belongs to the form that started it,
// a report to the list it is kept in.
const TAB_OF = {
  compose: "compose",
  run: "compose",
  report: "reports",
  reports: "reports",
  method: "method",
  settings: "settings",
};

function parseRoute() {
  const [raw, query = ""] = location.hash.replace(/^#\/?/, "").split(/\?(.*)/s);
  const cut = raw.indexOf("/");
  const head = cut < 0 ? raw : raw.slice(0, cut);
  let arg = "";
  try {
    arg = cut < 0 ? "" : decodeURIComponent(raw.slice(cut + 1));
  } catch {
    arg = "";
  }
  if (head === "run") return arg ? { view: "run", id: arg } : { view: "compose" };
  if (head === "report") return arg ? { view: "report", id: arg } : { view: "reports" };
  if (head === "reports") {
    const params = new URLSearchParams(query);
    return { view: "reports", q: params.get("q") || "", printer: params.get("printer") };
  }
  // `settings/printer/NAME` and `settings/filament/PROFILE` open at that entry.
  if (head === "settings") {
    const slash = arg.indexOf("/");
    return slash < 0 ? { view: "settings" } : { view: "settings", kind: arg.slice(0, slash), name: arg.slice(slash + 1) };
  }
  if (head === "method") return { view: head };
  return { view: "compose" };
}

function go(hash, replace) {
  if (replace) location.replace(hash);
  else location.hash = hash;
}

function show(route, first) {
  const from = state.route.view;
  if (from === "reports") state.list.scroll = window.scrollY;
  state.route = route;
  stopRun();
  for (const section of document.querySelectorAll("[data-view]")) {
    section.hidden = section.dataset.view !== route.view;
  }
  for (const link of document.querySelectorAll("[data-tab]")) {
    if (link.dataset.tab === TAB_OF[route.view]) link.setAttribute("aria-current", "page");
    else link.removeAttribute("aria-current");
  }
  document.title = `${TITLES[route.view]} · printlab`;
  renderNotice();
  if (route.view === "compose") enterCompose();
  else if (route.view === "run") enterRun(route.id);
  else if (route.view === "report") enterReport(route.id);
  else if (route.view === "reports") enterReports();
  else if (route.view === "method") enterMethod();
  else if (route.view === "settings") enterSettings();
  if (!first) {
    window.scrollTo(0, route.view === "reports" && from === "report" ? state.list.scroll : 0);
    // Settings opened at one entry has put the focus there.
    if (!(route.view === "settings" && route.kind)) $("main").focus({ preventScroll: true });
  }
}

function renderNotice() {
  const cfg = state.cfg;
  let message = "";
  let toSettings = false;
  if (state.offline) {
    message = "Cannot reach the service. Trying again every few seconds.";
  } else if (cfg && (cfg.missing || []).length) {
    const noPrinter = !cfg.printers.length;
    const noModel = !modelSet(cfg);
    if (noPrinter && noModel) message = "Two things to set up before the first diagnosis: a printer and the model.";
    else if (noPrinter) message = "Add a printer before the first diagnosis.";
    else if (noModel) message = "Set the model before the first diagnosis.";
    else message = cfg.missing.map(sentenceCase).join(". ");
    toSettings = state.route.view !== "settings";
  } else if (cfg && cfg.demo) {
    message = "This is the demo. The printer, its files and the model are made up, and nothing leaves this computer.";
  }
  $("notice").hidden = !message;
  $("notice-text").textContent = message;
  $("notice-action").hidden = !toSettings;
  // The dot on the Settings tab: something there needs doing, or a change
  // made there has not been saved.
  $("settings-flag").hidden = !((cfg && (cfg.missing || []).length) || state.settings.dirty);
}

// ---------------------------------------------------------------------------
// start-up
// ---------------------------------------------------------------------------

async function connect() {
  try {
    state.cfg = await api("/api/config");
  } catch {
    state.offline = true;
    renderNotice();
    syncCompose();
    setTimeout(connect, 3000);
    return;
  }
  state.offline = false;
  choosePrinter();
  show(parseRoute(), true);
  refreshHealth();
  resumeJob();
}

/** After settings change: the printers and the model may be different ones. */
async function reloadConfig() {
  try {
    state.cfg = await api("/api/config");
  } catch {
    return;
  }
  choosePrinter();
  // The same printer may have a new address: read its lists again, and an
  // error from the old one no longer stands.
  state.prints.at = 0;
  state.prints.error = null;
  state.files.list = null;
  state.files.error = null;
  renderNotice();
  refreshHealth();
}

function choosePrinter() {
  const list = state.cfg.printers || [];
  const saved = store.get("localStorage", KEY_PRINTER);
  const keep =
    list.find((p) => p.name === state.printer) || list.find((p) => p.name === saved) || list[0] || null;
  const name = keep ? keep.name : null;
  if (name !== state.printer) {
    state.printer = name;
    state.pick = null;
    resetLists();
  }
}

/** Forget both lists. The objects stay the same ones, and their tokens move
 *  on, so an answer still on its way for the old printer is dropped. */
function resetLists() {
  Object.assign(state.prints, {
    list: [],
    total: 0,
    more: false,
    query: "",
    searched: null,
    loading: false,
    error: null,
    at: 0,
    token: state.prints.token + 1,
  });
  Object.assign(state.files, { list: null, loading: false, error: null, token: state.files.token + 1 });
  $("print-search").value = "";
  $("file-search").value = "";
}

async function refreshHealth() {
  try {
    const list = await api("/api/printers");
    state.health = {};
    for (const one of list) state.health[one.name] = one;
  } catch {
    return; // the dots stay as they were
  }
  renderPrinterButton();
  if ($("printer-dialog").open) renderPrinterList();
  // Settings may have been drawn before this answer came.
  for (const row of $("s-printers").querySelectorAll(".printer")) syncPrinterRow(row);
}

/** A run that was started before the page was closed or put to sleep. */
async function resumeJob() {
  const id = store.get("localStorage", KEY_JOB);
  if (!id || state.route.view !== "compose") return;
  try {
    const job = await api(`/api/jobs/${encodeURIComponent(id)}`);
    if (job.status === "running") {
      go(`#/run/${encodeURIComponent(id)}`);
      return;
    }
    store.set("localStorage", KEY_JOB, null);
    if (job.status === "done" && job.report) {
      state.reports.set(job.report.id, job.report);
    state.list.stale = true;
      toast("The diagnosis you started is ready.");
      go(`#/report/${encodeURIComponent(job.report.id)}`);
    }
  } catch {
    store.set("localStorage", KEY_JOB, null);
  }
}

// ---------------------------------------------------------------------------
// the form: which printer
// ---------------------------------------------------------------------------

function healthClass(health) {
  if (!health) return "wait";
  if (health.ok) return "ok";
  return health.moonraker ? "wait" : "bad";
}

function healthWords(health) {
  if (!health) return "Checking";
  if (health.ok) return "Ready";
  if (!health.moonraker) return "Not reachable";
  return `Klipper is ${words(health.klippy_state) || "not ready"}`;
}

function limitWords(printer) {
  const limit = `${trimNum(printer.ceiling_mm3_s, 1)} mm³/s limit`;
  return printer.ceiling_measured ? limit : `${limit}, assumed`;
}

function renderPrinterButton() {
  if (!state.cfg) return;
  const list = state.cfg.printers || [];
  const printer = printerByName(state.printer);
  const health = printer && state.health[printer.name];
  $("printer-dot").className = `dot ${printer ? healthClass(health) : ""}`.trim();
  if (!printer) {
    $("printer-name").textContent = "No printer yet";
    $("printer-state").textContent = "Add one in Settings";
    $("printer-more").textContent = "Settings";
    return;
  }
  $("printer-name").textContent = printer.label || printer.name;
  $("printer-state").textContent = `${healthWords(health)} · ${trimNum(printer.nozzle_mm)} mm nozzle · ${limitWords(printer)}`;
  $("printer-more").textContent = list.length > 1 ? "Change" : "Details";
}

function renderPrinterList() {
  const all = state.cfg.printers || [];
  const query = $("printer-search").value.trim().toLowerCase();
  $("printer-search-wrap").hidden = all.length <= 6;
  const list = $("printer-list");
  // The health answer can land while someone is moving through the list: the
  // row they were on keeps the focus.
  const focused = list.contains(document.activeElement) ? document.activeElement.value : null;
  list.replaceChildren();
  for (const printer of all) {
    const hay = `${printer.name} ${printer.label || ""} ${printer.url}`.toLowerCase();
    if (query && !hay.includes(query)) continue;
    const health = state.health[printer.name];
    const radio = h("input", { type: "radio", name: "printer", value: printer.name });
    radio.checked = printer.name === state.printer;
    const row = h(
      "label",
      { class: "pick" },
      radio,
      h("span", { class: "pick-title" }, h("span", { class: `dot ${healthClass(health)}` }), printer.label || printer.name),
      h("span", { class: "pick-mark", "aria-hidden": "true" }),
      h(
        "span",
        { class: "pick-meta" },
        h("span", { text: healthWords(health) }),
        h("span", { text: `${trimNum(printer.nozzle_mm)} mm nozzle` }),
        h("span", { text: limitWords(printer) }),
        h("span", { text: printer.url })
      )
    );
    if (health && !health.ok && health.problem) row.append(h("span", { class: "pick-warn", text: sentenceCase(health.problem) }));
    list.append(row);
  }
  if (!list.children.length) list.append(h("p", { class: "empty", text: `No printer matches “${query}”.` }));
  if (focused !== null) {
    const again = Array.from(list.querySelectorAll('input[name="printer"]')).find((r) => r.value === focused);
    if (again) again.focus({ preventScroll: true });
  }
}

function selectPrinter(name) {
  if (state.printer === name || !printerByName(name)) return;
  state.printer = name;
  store.set("localStorage", KEY_PRINTER, name);
  state.pick = null;
  state.draft += 1;
  state.composeError = "";
  resetLists();
  renderPrinterButton();
  loadHistory();
  if (!$("panel-files").hidden) loadFiles();
  syncCompose();
}

function openPrinters() {
  if (!state.cfg) return;
  if (!(state.cfg.printers || []).length) {
    go("#/settings");
    return;
  }
  $("printer-search").value = "";
  renderPrinterList();
  openDialog($("printer-dialog"));
  refreshHealth();
}

// ---------------------------------------------------------------------------
// the form: which print
// ---------------------------------------------------------------------------

const STATUS_WORDS = {
  completed: "Finished",
  cancelled: "Cancelled",
  error: "Failed",
  in_progress: "Printing",
  paused: "Paused",
  interrupted: "Interrupted",
  server_exit: "Moonraker stopped",
  klippy_shutdown: "Shut down",
  klippy_disconnect: "Disconnected",
};

const PAGE = 5;
const SEARCH_MOST = 50;

async function loadHistory({ append = false } = {}) {
  const name = state.printer;
  if (!name) {
    renderPrints();
    return;
  }
  const P = state.prints;
  const query = $("print-search").value.trim();
  const token = ++P.token;
  // Read before anything is redrawn: "Show more" is disabled while its page
  // loads, and a browser may take the focus off a control that is.
  const fromMore = append && document.activeElement === $("more");
  // A search is answered whole, from the start, so "more" asks for a longer
  // list; the unfiltered history is paged, so "more" asks for the next page.
  const params = new URLSearchParams();
  if (query) {
    params.set("q", query);
    params.set("limit", String(append ? Math.min(SEARCH_MOST, P.list.length + 10) : PAGE));
  } else {
    params.set("limit", String(PAGE));
    params.set("offset", String(append ? P.list.length : 0));
  }
  if (!append) P.list = [];
  P.loading = true;
  P.error = null;
  renderPrints();
  try {
    const body = await api(`/api/printers/${encodeURIComponent(name)}/history?${params}`);
    if (token !== P.token) return; // a newer question has replaced this one
    const jobs = body.jobs || [];
    // Paged by position: a print that finished between two pages moves the
    // rest down by one, and its neighbour would be listed twice.
    const have = new Set(P.list.map((j) => j.job_id));
    P.list = append && !query ? P.list.concat(jobs.filter((j) => !have.has(j.job_id))) : jobs;
    P.total = body.total === undefined || body.total === null ? P.list.length : body.total;
    P.more = Boolean(body.has_more) && !(query && P.list.length >= SEARCH_MOST);
    P.searched = body.searched || null;
    P.query = query;
    P.at = Date.now();
  } catch (e) {
    if (token !== P.token) return;
    P.error = e.message;
  }
  P.loading = false;
  renderPrints();
  // The focus goes back to "Show more", or to the last row once the last page
  // is in and the button is gone. Not if it has been put somewhere else since.
  const nowhere = !document.activeElement || document.activeElement === document.body;
  if (fromMore && (nowhere || document.activeElement === $("more"))) {
    const radios = $("prints").querySelectorAll('input[name="print"]:not(:disabled)');
    if (!$("more").hidden) $("more").focus();
    else if (radios.length) radios[radios.length - 1].focus();
  }
}

const pickedJob = (job) =>
  Boolean(state.pick && state.pick.job && state.pick.filename === job.filename && state.pick.job.job_id === job.job_id);

function renderPrints() {
  const P = state.prints;
  const box = $("prints");
  box.replaceChildren();
  $("more").hidden = true;
  $("history-note").textContent = "";
  if (!state.printer) {
    box.append(h("p", { class: "empty", text: "Add a printer in Settings and its recent prints are listed here." }));
    return;
  }
  if (P.loading && !P.list.length) {
    box.append(...skeletons(3));
    return;
  }
  if (P.error && !P.list.length) {
    box.append(problemBox(P.error, () => loadHistory()));
    return;
  }
  if (!P.list.length) {
    const text = P.query
      ? `No print matches “${P.query}”.`
      : "This printer has no print history. Look under All files.";
    box.append(h("p", { class: "empty", text }));
    return;
  }
  P.list.forEach((job, index) => {
    const radio = h("input", { type: "radio", name: "print", value: String(index) });
    radio.checked = pickedJob(job);
    radio.disabled = job.exists === false;
    const meta = h(
      "span",
      { class: "pick-meta" },
      h("span", { class: `pill ${cssToken(job.status)}`, text: STATUS_WORDS[job.status] || sentenceCase(words(job.status)) })
    );
    const when = fmtAge(job.end_time || job.start_time);
    if (when) meta.append(h("span", { text: when }));
    if (job.print_duration) meta.append(h("span", { text: `ran ${fmtDuration(job.print_duration)}` }));
    const row = h(
      "label",
      { class: "pick" },
      radio,
      h("span", { class: "pick-title", text: job.filename }),
      h("span", { class: "pick-mark", "aria-hidden": "true" }),
      meta
    );
    if (job.message) row.append(h("span", { class: "pick-warn", text: job.message }));
    if (job.exists === false) {
      row.append(h("span", { class: "pick-warn", text: "The file is no longer on the printer, so it cannot be read." }));
    }
    box.append(row);
  });
  $("more").hidden = !P.more;
  $("more").disabled = P.loading;
  $("more").textContent = P.loading ? "Reading…" : "Show more";
  if (P.error) $("history-note").textContent = sentenceCase(P.error);
  else if (P.query) {
    const reach = P.searched ? ` in the last ${P.searched} prints` : "";
    const found = plural(P.total, "match", "matches");
    $("history-note").textContent = P.list.length < P.total ? `${P.list.length} of ${found}${reach}` : `${found}${reach}`;
  } else if (P.more && P.total <= P.list.length) {
    // Some versions of Moonraker do not say how many there are in all.
    $("history-note").textContent = `the last ${P.list.length} prints`;
  } else if (P.total > P.list.length) $("history-note").textContent = `${P.list.length} of ${P.total} prints`;
  else $("history-note").textContent = plural(P.list.length, "print");
}

async function loadFiles() {
  const name = state.printer;
  const F = state.files;
  if (!name) {
    renderFiles();
    return;
  }
  const token = ++F.token;
  F.loading = true;
  F.error = null;
  renderFiles();
  try {
    const body = await api(`/api/printers/${encodeURIComponent(name)}/files`);
    if (token !== F.token) return;
    F.list = body.files || [];
  } catch (e) {
    if (token !== F.token) return;
    F.error = e.message;
  }
  F.loading = false;
  renderFiles();
}

const FILES_SHOWN = 60;

function renderFiles() {
  const F = state.files;
  const box = $("files");
  box.replaceChildren();
  $("files-note").textContent = "";
  if (!state.printer) {
    box.append(h("p", { class: "empty", text: "Add a printer in Settings and its files are listed here." }));
    return;
  }
  if (F.loading) {
    box.append(...skeletons(3));
    return;
  }
  if (F.error) {
    box.append(problemBox(F.error, loadFiles));
    return;
  }
  const all = F.list || [];
  const query = $("file-search").value.trim().toLowerCase();
  const found = all.filter((f) => !query || f.filename.toLowerCase().includes(query));
  if (!found.length) {
    const text = all.length ? `No file matches “${query}”.` : "The printer has no G-code files.";
    box.append(h("p", { class: "empty", text }));
    return;
  }
  for (const file of found.slice(0, FILES_SHOWN)) {
    const radio = h("input", { type: "radio", name: "file", value: file.filename });
    radio.checked = Boolean(state.pick && state.pick.filename === file.filename);
    const meta = h("span", { class: "pick-meta" });
    for (const part of [
      fmtBytes(file.size),
      file.modified ? `saved ${fmtAge(file.modified)}` : "",
      file.estimated_time ? `about ${fmtDuration(file.estimated_time)} to print` : "",
      file.slicer || "",
    ]) {
      if (part) meta.append(h("span", { text: part }));
    }
    box.append(
      h(
        "label",
        { class: "pick" },
        radio,
        h("span", { class: "pick-title", text: file.filename }),
        h("span", { class: "pick-mark", "aria-hidden": "true" }),
        meta
      )
    );
  }
  $("files-note").textContent =
    found.length > FILES_SHOWN
      ? `Showing ${FILES_SHOWN} of ${found.length}. Search to narrow it down.`
      : plural(found.length, "file");
}

/** Make both lists show the same choice without redrawing the one in use. */
function syncPicks() {
  for (const radio of $("prints").querySelectorAll('input[name="print"]')) {
    const job = state.prints.list[Number(radio.value)];
    radio.checked = Boolean(job && pickedJob(job));
  }
  for (const radio of $("files").querySelectorAll('input[name="file"]')) {
    radio.checked = Boolean(state.pick && state.pick.filename === radio.value);
  }
}

function pick(filename, job) {
  // A file chosen by name keeps the job it was chosen with only if it is the
  // same file; otherwise the report would describe a print that was not asked
  // about.
  const kept = state.pick && state.pick.filename === filename ? state.pick.job : null;
  state.pick = { filename, job: job || kept || null };
  state.draft += 1;
  state.composeError = "";
  syncPicks();
  syncCompose();
}

function showPanel(which) {
  const files = which === "files";
  $("tab-history").setAttribute("aria-selected", String(!files));
  $("tab-files").setAttribute("aria-selected", String(files));
  $("tab-history").tabIndex = files ? -1 : 0;
  $("tab-files").tabIndex = files ? 0 : -1;
  $("panel-history").hidden = files;
  $("panel-files").hidden = !files;
  if (files && state.files.list === null && !state.files.loading) loadFiles();
}

// ---------------------------------------------------------------------------
// the form: photos
// ---------------------------------------------------------------------------

// A phone camera makes twelve megapixels and several megabytes. A vision model
// looks at about one megapixel of that, and the upload is the part a phone on
// Wi-Fi feels. So a photo is reduced here, before it is sent: long edge to
// PHOTO_EDGE pixels, saved as JPEG. That also turns a format the service does
// not take (HEIC from an iPhone) into one it does, where the browser can read
// it at all.
const PHOTO_EDGE = 1600;
const SENDABLE = /^image\/(jpeg|png|webp|gif)$/;
const SMALL_ENOUGH = 1200000;

async function decodeImage(file) {
  if (typeof createImageBitmap === "function") {
    try {
      return await createImageBitmap(file, { imageOrientation: "from-image" });
    } catch {
      try {
        return await createImageBitmap(file);
      } catch {
        /* the element below is the last way */
      }
    }
  }
  const url = URL.createObjectURL(file);
  try {
    const img = new Image();
    img.src = url;
    await img.decode();
    return img;
  } finally {
    URL.revokeObjectURL(url);
  }
}

const canvasJpeg = (canvas, quality) => new Promise((resolve) => canvas.toBlob(resolve, "image/jpeg", quality));

async function shrink(file, maxBytes) {
  const img = await decodeImage(file);
  const width = img.naturalWidth || img.width;
  const height = img.naturalHeight || img.height;
  if (!width || !height) throw new Error("no pixels");
  const scale = Math.min(1, PHOTO_EDGE / Math.max(width, height));
  const canvas = document.createElement("canvas");
  canvas.width = Math.max(1, Math.round(width * scale));
  canvas.height = Math.max(1, Math.round(height * scale));
  const ctx = canvas.getContext("2d");
  // JPEG has no transparency: without this a cut-out screenshot goes black.
  ctx.fillStyle = "#ffffff";
  ctx.fillRect(0, 0, canvas.width, canvas.height);
  ctx.drawImage(img, 0, 0, canvas.width, canvas.height);
  if (typeof img.close === "function") img.close();
  for (const quality of [0.86, 0.7, 0.5]) {
    const blob = await canvasJpeg(canvas, quality);
    if (blob && blob.size <= maxBytes) return blob;
  }
  throw new Error("still too large");
}

function readBase64(blob) {
  return new Promise((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => {
      const url = String(reader.result);
      resolve(url.slice(url.indexOf(",") + 1));
    };
    reader.onerror = () => reject(reader.error);
    reader.readAsDataURL(blob);
  });
}

/** One photo, ready to send, or null when this browser cannot read it. */
async function preparePhoto(file, maxBytes) {
  const sendable = SENDABLE.test(file.type);
  let blob = null;
  if (sendable && file.size <= Math.min(maxBytes, SMALL_ENOUGH)) {
    blob = file;
  } else {
    try {
      blob = await shrink(file, maxBytes);
    } catch {
      if (sendable && file.size <= maxBytes) blob = file;
    }
  }
  if (!blob) return null;
  const converted = blob !== file;
  const base = file.name || "photo";
  try {
    return {
      name: converted ? `${base.replace(/\.[^.]+$/, "")}.jpg` : base,
      media_type: converted ? "image/jpeg" : file.type,
      data: await readBase64(blob),
      url: URL.createObjectURL(blob),
    };
  } catch {
    return null;
  }
}

const photoLimits = () => (state.cfg && state.cfg.limits) || { max_images: 6, max_image_bytes: 8 * 1048576 };

// One at a time: six photos decoded at once is more memory than a phone gives
// a page.
let photoQueue = Promise.resolve();

function addPhotos(fileList) {
  const files = Array.from(fileList || []);
  if (!files.length) return;
  photoQueue = photoQueue.then(() => takePhotos(files)).catch(() => {});
}

async function takePhotos(files) {
  const limits = photoLimits();
  state.photoProblems = [];
  // A diagnosis started now would go without the photos still being read.
  state.preparing = true;
  syncCompose();
  try {
    for (const file of files) {
      const name = file.name || "That file";
      const isImage = /^image\//.test(file.type) || /\.(jpe?g|png|webp|gif|heic|heif)$/i.test(file.name || "");
      if (!isImage) {
        state.photoProblems.push(`${name} is not a photo.`);
        continue;
      }
      if (state.photos.length >= limits.max_images) {
        state.photoProblems.push(`${limits.max_images} photos is the most. The rest were left out.`);
        break;
      }
      $("photo-note").textContent = `Reading ${name}…`;
      const photo = await preparePhoto(file, limits.max_image_bytes);
      if (photo) {
        state.photos.push(photo);
        state.draft += 1;
      }
      else state.photoProblems.push(`${name} could not be read by this browser. Send a JPEG or a PNG instead.`);
      renderThumbs();
    }
  } finally {
    state.preparing = false;
    renderThumbs();
    syncCompose();
  }
}

function renderThumbs() {
  const list = $("thumbs");
  list.replaceChildren();
  state.photos.forEach((photo, index) => {
    const remove = h("button", { type: "button", "aria-label": `Remove ${photo.name}` });
    remove.addEventListener("click", () => {
      const hadFocus = document.activeElement === remove;
      URL.revokeObjectURL(photo.url);
      state.photos.splice(index, 1);
      state.photoProblems = [];
      state.draft += 1;
      renderThumbs();
      syncCompose();
      // The button went with its photo: the focus goes to the next one, or
      // back to choosing photos.
      if (hadFocus) {
        const left = $("thumbs").querySelectorAll(".thumb button");
        (left[Math.min(index, left.length - 1)] || $("picker")).focus();
      }
    });
    list.append(
      h(
        "li",
        { class: "thumb" },
        h("figure", null, h("img", { src: photo.url, alt: `Photo ${index + 1}` }), h("figcaption", { text: photo.name })),
        remove
      )
    );
  });
  const parts = [];
  if (state.photos.length) parts.push(`${state.photos.length} of ${photoLimits().max_images} photos.`);
  parts.push(...state.photoProblems);
  if (state.photos.length && state.cfg && state.cfg.llm && !state.cfg.llm.send_images) {
    parts.push("Photos are switched off in Settings, so the model will not see them.");
  }
  $("photo-note").textContent = parts.join(" ");
}

// ---------------------------------------------------------------------------
// the form: sending it
// ---------------------------------------------------------------------------

function enterCompose() {
  if (!state.cfg) return;
  renderPrinterButton();
  const P = state.prints;
  if (state.printer && !P.loading && !P.error && !P.at) loadHistory();
  else renderPrints();
  if (!$("panel-files").hidden) {
    if (state.files.list === null && !state.files.loading) loadFiles();
    else renderFiles();
  }
  renderThumbs();
  syncCompose();
}

function syncCompose() {
  const cfg = state.cfg;
  let text = "";
  let cls = "";
  let ready = false;
  if (state.offline) text = "Waiting for the service.";
  else if (!cfg) text = "Connecting…";
  else if (!(cfg.printers || []).length) text = "Add a printer in Settings first.";
  else if (!modelSet(cfg)) text = "Set the model in Settings first.";
  else if (!state.pick) text = "Pick the print to look at.";
  else {
    ready = true;
    const photos = state.photos.length ? plural(state.photos.length, "photo") : "no photos";
    text = `${shortName(state.pick.filename)}, ${photos}`;
  }
  if (state.composeError) {
    text = state.composeError;
    cls = "err";
  }
  if (state.preparing) {
    text = "Reading the photos…";
    cls = "";
  }
  if (state.sending) {
    text = "Sending…";
    cls = "";
  }
  $("status").textContent = text;
  $("status").className = `actionbar-text ${cls}`.trim();
  $("diagnose").disabled = !ready || state.sending || state.preparing;
}

/** The form as it was before anything was entered: the next diagnosis is of
 *  another print, and the last one's photos do not belong to it. */
function clearDraft() {
  for (const photo of state.photos) URL.revokeObjectURL(photo.url);
  state.photos = [];
  state.photoProblems = [];
  state.pick = null;
  state.composeError = "";
  state.lastRequest = null;
  $("notes").value = "";
  store.set("sessionStorage", KEY_NOTES, null);
  const unsure = document.querySelector('input[name="spool"][value=""]');
  if (unsure) unsure.checked = true;
  state.prints.at = 0; // the print just diagnosed may have a newer neighbour
}

function buildRequest() {
  const notes = [$("notes").value.trim()];
  const spool = document.querySelector('input[name="spool"]:checked');
  if (spool && spool.value) notes.push(`Spool: ${spool.value}.`);
  return {
    printer: state.printer,
    filename: state.pick.filename,
    notes: notes.filter(Boolean).join("\n") || null,
    images: state.photos.map(({ name, media_type, data }) => ({ name, media_type, data })),
    // The history entry goes back as it came: that this attempt was cancelled
    // after 27 minutes, or stopped by Klipper with a message, is evidence.
    source: state.pick.job || null,
  };
}

/** Send a request. `draft` is the form's number when the request was built:
 *  the run belongs to that form, not to whatever the form holds by the time
 *  the service answers, or when the same request is sent again later. */
async function submit(request, draft) {
  if (state.sending) return;
  state.sending = true;
  state.composeError = "";
  state.lastRequest = { request, draft };
  syncCompose();
  try {
    const job = await postJson("/api/jobs", request);
    store.set("localStorage", KEY_JOB, job.id);
    state.sentDraft.set(job.id, draft);
    go(`#/run/${encodeURIComponent(job.id)}`);
  } catch (e) {
    if (e.status === 404 || e.status === 405) {
      startDirect(request, draft);
    } else {
      state.composeError = sentenceCase(e.message);
      if (state.route.view !== "compose") go("#/");
    }
  } finally {
    state.sending = false;
    syncCompose();
  }
}

/** Clear the form after a run, unless it has been changed since that run was
 *  sent: someone who started on the next print while waiting keeps it. A run
 *  picked up after a reload counts from the reload. */
function clearDraftIfSent(sent) {
  if (state.draft === (sent === undefined ? 0 : sent)) clearDraft();
}

/** The one-request way, for a service that has no jobs. The page has to stay
 *  open for this one. */
function startDirect(request, draft) {
  const run = {
    started: Date.now(),
    file: request.filename,
    printer: request.printer,
    error: null,
    status: 0,
    draft,
  };
  state.direct = run;
  postJson("/api/diagnose", request).then(
    (report) => {
      state.reports.set(report.id, report);
      if (state.direct !== run) return;
      state.direct = null;
      clearDraftIfSent(run.draft);
      if (state.route.view === "run") go(`#/report/${encodeURIComponent(report.id)}`, true);
      else toast("The diagnosis is ready under Reports.");
    },
    (e) => {
      run.error = e.message;
      run.status = e.status;
      if (state.direct === run && state.route.view === "run") runFailed(run.error, run.status);
    }
  );
  // "Try again" on this same view changes no address, so nothing would redraw
  // it and the old error would stay up during the new run.
  if (location.hash === "#/run/direct") show(parseRoute(), false);
  else go("#/run/direct");
}

// ---------------------------------------------------------------------------
// a run in progress
// ---------------------------------------------------------------------------

const STAGES = [
  { id: "reading", title: "Reading the file", detail: "from the printer" },
  { id: "measuring", title: "Measuring it", detail: "flow, travel, retraction, and what each line rests on" },
  { id: "asking", title: "Asking the model", detail: "" },
  { id: "checking", title: "Checking the answers against the file", detail: "a change the file argues against is marked" },
];

function stopRun() {
  state.run.token += 1;
  clearTimeout(state.run.timer);
  clearInterval(state.run.tick);
  state.run.busy = false;
}

function renderStages(stage, status, samples) {
  const name = stage && stage.stage;
  const at = status === "done" ? STAGES.length : Math.max(0, STAGES.findIndex((s) => s.id === name));
  const sig = `${at}/${status}/${stage && stage.sample}/${samples}`;
  if (sig === state.run.sig) return; // the list is announced; do not repeat it
  state.run.sig = sig;
  const list = $("run-steps");
  list.replaceChildren();
  STAGES.forEach((s, i) => {
    let detail = s.detail;
    if (s.id === "asking") {
      if (i === at && stage && stage.of > 1) detail = `answer ${stage.sample} of ${stage.of}`;
      else if (samples > 1) detail = `${samples} answers, to see how far they agree`;
      else detail = "one answer";
    }
    let cls = "";
    if (i < at) cls = "done";
    else if (i === at) cls = status === "failed" ? "failed" : "now";
    // The tick, the ring and the colour are pictures: a screen reader is told.
    const said = { done: "done", now: "in progress", failed: "failed" }[cls] || "not yet";
    list.append(
      h(
        "li",
        { class: `stage ${cls}`.trim(), "aria-current": cls === "now" ? "step" : null },
        h("div", null, s.title, h("span", { class: "visually-hidden", text: `, ${said}` }), h("small", { text: detail }))
      )
    );
  });
}

function startClock(elapsedSeconds) {
  const base = Date.now() - elapsedSeconds * 1000;
  const draw = () => {
    $("run-clock").textContent = `Running for ${fmtClock((Date.now() - base) / 1000)}`;
  };
  clearInterval(state.run.tick);
  draw();
  state.run.tick = setInterval(draw, 500);
}

function runSubject(file, printerName) {
  const printer = printerByName(printerName);
  const on = printer ? printer.label || printer.name : printerName;
  if (file && on) return `${shortName(file)} on ${on}`;
  return file ? shortName(file) : "";
}

function enterRun(id) {
  const token = state.run.token;
  state.run.sig = "";
  $("run-title").textContent = "Working on it";
  $("run-sub").textContent = "";
  $("run-usual").textContent = "";
  $("run-error").hidden = true;
  $("run-clock").hidden = false;
  $("run-note").hidden = false;
  const samples = (state.cfg && state.cfg.llm && state.cfg.llm.samples) || 1;
  if (id === "direct") {
    const run = state.direct;
    if (!run) {
      go("#/", true);
      return;
    }
    $("run-sub").textContent = runSubject(run.file, run.printer);
    $("run-note").textContent = "Keep this page open until it is done. This service is an older one and cannot carry on without it.";
    renderStages({ stage: "asking" }, "running", samples);
    startClock((Date.now() - run.started) / 1000);
    if (run.error) runFailed(run.error, run.status);
    return;
  }
  showUsualTime();
  $("run-note").textContent = "You can lock your phone or leave this page. The report will be waiting under Reports.";
  renderStages(null, "running", samples);
  startClock(0);
  poll(id, token);
}

/** Two minutes with nothing to compare them to is a long time. The last report
 *  says how long this model takes on this network. */
async function showUsualTime() {
  const token = state.run.token;
  try {
    const body = await api("/api/reports?limit=1");
    const last = (body.reports || [])[0];
    const model = state.cfg && state.cfg.llm && state.cfg.llm.model;
    if (token !== state.run.token || !last || !last.model_seconds || last.model !== model) return;
    $("run-usual").textContent = `The last one took ${fmtDuration(last.model_seconds)}.`;
  } catch {
    /* the clock is enough */
  }
}

async function poll(id, token) {
  if (state.run.busy) return;
  state.run.busy = true;
  let job;
  try {
    job = await api(`/api/jobs/${encodeURIComponent(id)}`);
  } catch (e) {
    if (token !== state.run.token) return;
    state.run.busy = false;
    if (e.status === 404) {
      store.set("localStorage", KEY_JOB, null);
      runFailed(
        "The service no longer knows this run: it has been restarted, or the run ended long ago. If it finished, its report is under Reports.",
        404
      );
      return;
    }
    $("run-sub").textContent = "Lost the connection. Still trying. The run goes on without this page.";
    state.run.timer = setTimeout(() => poll(id, token), 3000);
    return;
  }
  if (token !== state.run.token) return;
  state.run.busy = false;
  $("run-sub").textContent = runSubject(job.file, job.printer);
  if (job.status === "running") {
    renderStages(job.stage, "running", job.samples);
    startClock(job.elapsed_s || 0);
    state.run.timer = setTimeout(() => poll(id, token), job.elapsed_s < 30 ? 800 : 2000);
    return;
  }
  store.set("localStorage", KEY_JOB, null);
  if (job.status === "done" && job.report) {
    state.reports.set(job.report.id, job.report);
    state.list.stale = true;
    clearDraftIfSent(state.sentDraft.get(id));
    state.sentDraft.delete(id);
    go(`#/report/${encodeURIComponent(job.report.id)}`, true);
    return;
  }
  renderStages(job.stage, "failed", job.samples);
  runFailed(job.error || "The run ended without a report.", job.http_status);
}

function runFailed(message, status) {
  clearInterval(state.run.tick);
  clearTimeout(state.run.timer);
  $("run-title").textContent = "It did not finish";
  $("run-clock").hidden = true;
  $("run-usual").textContent = "";
  $("run-note").hidden = true;
  $("run-error").hidden = false;
  $("run-error-text").textContent = sentenceCase(message);
  // A 412 is "not set up yet" and a 502 is "the model or the printer did not
  // answer": for both, the place to look is Settings, which can test them.
  $("run-settings").hidden = !(status === 412 || status === 502);
  $("run-retry").hidden = !state.lastRequest;
}

// ---------------------------------------------------------------------------
// a report
// ---------------------------------------------------------------------------
//
// The order is the order it is used in: what went wrong, what to change, what
// to check before printing, then the evidence. On a wide screen the evidence
// sits beside the changes; on a phone it follows them.

async function enterReport(id) {
  const box = $("report");
  let report = state.reports.get(id);
  if (!report) {
    box.replaceChildren(...skeletons(4));
    try {
      report = await api(`/api/reports/${encodeURIComponent(id)}`);
      state.reports.set(id, report);
    } catch (e) {
      if (state.route.view !== "report" || state.route.id !== id) return;
      const gone = e.status === 404;
      const text = gone
        ? "There is no such report. It was deleted, or it was made while reports were not being kept."
        : e.message;
      box.replaceChildren(
        problemBox(text, gone ? null : () => enterReport(id)),
        h("p", null, h("a", { class: "btn", href: "#/reports", text: "All reports" }))
      );
      return;
    }
  }
  if (state.route.view !== "report" || state.route.id !== id) return;
  box.replaceChildren(...reportNodes(report));
}

function section(title, small, ...kids) {
  const head = h("h2", null, title);
  if (small) head.append(" ", h("small", { text: small }));
  return h("section", null, head, ...kids);
}

/** A section that is looked up rather than read: on a phone it is its heading
 *  until it is tapped, so that what to do is not nine screens long. */
function lookUp(node) {
  if (!node || WIDE.matches) return node;
  const [head, ...rest] = [...node.childNodes];
  node.replaceChildren(h("details", { class: "lookup" }, h("summary", null, head), ...rest));
  return node;
}

/** `under_extrusion` in the middle of a sentence, as words. */
const plainIds = (text) => String(text).replace(/\b[a-z]+(?:_[a-z]+)+\b/g, words);

/** A setting's name in words, from what the report itself carries. */
function labeller(report) {
  const names = new Map();
  const sliced = ((report.evidence || {}).sliced_with || {}).settings || [];
  for (const s of sliced) names.set(s.key, s.label);
  for (const c of (report.diagnosis || {}).changes || []) names.set(c.key, c.label);
  return (key) => names.get(key) || sentenceCase(words(key));
}

/** The first sentence, and the rest, without the note about sampling that the
 *  service appends: the page draws that from the numbers instead. */
function splitSummary(summary) {
  let prose = String(summary || "").split("\n\n[")[0].trim();
  // Only the note, and no sentence before it.
  if (prose.startsWith("[")) prose = "";
  const match = prose.match(/^[\s\S]+?[.!?](?=\s|$)/);
  const head = match ? match[0] : prose;
  if (!head || head.length > 150) return { head: "", rest: prose };
  return { head, rest: prose.slice(head.length).trim() };
}

// How the service's warning about answers that named different faults begins
// (DISAGREED in pl-diagnose). The row of votes says the same thing, so that
// warning is not listed again under it.
const DISAGREED = "the answers disagreed about the fault";

function agreementNode(a) {
  if (!a || !a.usable) return null;
  const fault = words(a.primary) || "no fault";
  let text;
  if (a.usable === 1) text = `One answer, naming ${fault}`;
  else if (a.votes >= a.usable) text = `All ${a.usable} answers name ${fault}`;
  else text = `${a.votes} of ${a.usable} answers name ${fault}`;
  const votes = h("span", { class: "votes", "aria-hidden": "true" });
  for (let i = 0; i < a.usable; i += 1) votes.append(h("i", { class: i < a.votes ? "yes" : null }));
  const node = h("div", { class: "agree" }, votes, h("span", { text }));
  const others = new Map();
  for (const f of a.per_sample || []) {
    if (f !== a.primary) others.set(f, (others.get(f) || 0) + 1);
  }
  const notes = [];
  if (a.usable === 1) notes.push("With one answer there is nothing to compare it with. Ask for three in Settings.");
  if (others.size) {
    const named = [...others].map(([f, n]) => `${n} named ${words(f)}`).join(", ");
    notes.push(`${sentenceCase(named)}. The changes are everything the answers suggested, the most supported first.`);
  }
  if (a.requested > a.usable) notes.push(`${a.requested - a.usable} of ${a.requested} answers could not be read.`);
  if (notes.length) node.append(h("span", { class: "sub", text: notes.join(" ") }));
  return node;
}

function verdictNode(report) {
  const d = report.diagnosis || {};
  const a = d.agreement || {};
  const { head, rest } = splitSummary(d.summary);
  const printer = printerByName(report.printer);
  const where = [shortName(report.file), printer ? printer.label || printer.name : report.printer, fmtWhen(report.created_at)]
    .filter(Boolean)
    .join(" · ");
  const node = h(
    "header",
    { class: "verdict" },
    h("p", { class: "sub", text: where }),
    h("h1", { text: head || sentenceCase(words(a.primary)) || "Diagnosis" })
  );
  if (rest) node.append(h("p", { class: "prose", text: rest }));
  const agree = agreementNode(a);
  if (agree) node.append(agree);
  // An assumed ceiling has a section of its own that says what to do about it.
  const guessed = guesses(report).length > 0;
  const caveats = (report.warnings || []).filter(
    (w) => !String(w).startsWith(DISAGREED) && !(guessed && /^the melt ceiling for .* is assumed/.test(w))
  );
  if (caveats.length) {
    const list = h("ul", { class: "plain" });
    for (const w of caveats) list.append(h("li", { text: sentenceCase(w) }));
    const title = caveats.length === 1 ? "One thing to keep in mind" : `${caveats.length} things to keep in mind`;
    const fold = h("details", { class: "fold caveats" }, h("summary", { text: title }), h("div", { class: "callout warn" }, list));
    fold.open = WIDE.matches;
    node.append(fold);
  }
  return node;
}

const SCOPE_WORDS = {
  filament: "filament setting",
  process: "process setting",
  machine: "printer setting",
  external: "outside the slicer",
};

function deltaNode(c) {
  const to = c.value !== null && c.value !== undefined ? trimNum(c.value) : c.value_text;
  const from = c.current && c.current !== "unknown" ? String(c.current) : "";
  const node = h("p", { class: "delta" });
  if (to === null || to === undefined || to === "") {
    node.append(h("span", { class: "to", text: { up: "Raise it", down: "Lower it" }[c.direction] || "Change it" }));
    if (from) node.append(h("span", { class: "unit", text: `from ${from}${c.unit ? ` ${c.unit}` : ""}` }));
    return node;
  }
  if (from) {
    node.append(
      h("span", { class: "from" }, h("span", { class: "visually-hidden", text: "from " }), from),
      h("span", { class: "arrow" }, h("span", { class: "visually-hidden", text: "to" }), h("span", { "aria-hidden": "true", text: "→" }))
    );
  }
  node.append(h("span", { class: "to", text: to }));
  if (c.unit) node.append(h("span", { class: "unit", text: c.unit }));
  return node;
}

/** Where a setting is and why to change it. */
function changeDetail(c, usable, showHow) {
  const out = [];
  const tags = h("div", { class: "tags" });
  if (c.current_from === "file") tags.append(h("span", { class: "tag measured", text: "now, read from the file" }));
  else if (c.current && c.current !== "unknown") tags.append(h("span", { class: "tag", text: "now, as the model read it" }));
  if (c.origin === "maker") tags.append(h("span", { class: "tag measured", text: "the maker's figure" }));
  else if (c.origin === "file") tags.append(h("span", { class: "tag measured", text: "from the file; no answer named it" }));
  if (usable > 1 && c.support > 0) {
    tags.append(h("span", { class: c.support >= usable ? "tag ok" : "tag", text: `${c.support} of ${usable} answers` }));
  }
  if (c.clamped_from !== null && c.clamped_from !== undefined) {
    tags.append(h("span", { class: "tag caution", text: `the model asked for ${trimNum(c.clamped_from)}; held to a sane range` }));
  }
  if (tags.children.length) out.push(tags);
  if (c.path) {
    const crumbs = h("p", { class: "crumbs" });
    for (const step of String(c.path).split(" > ")) crumbs.append(h("span", { text: step }));
    out.push(crumbs);
    if (showHow && c.how_to_open) out.push(h("p", { class: "sub", text: `Opens from ${c.how_to_open}.` }));
  }
  if (c.why) out.push(h("p", { class: "why", text: c.why }));
  if (c.runtime_script) {
    const tried = h(
      "div",
      { class: "tried" },
      h("p", { class: "sub", text: "Try it on the printer now, before slicing again:" }),
      codeLine(c.runtime_script)
    );
    // What else the line changes: a test that moves two things must say so.
    if (c.runtime_note) tried.append(h("p", { class: "sub", text: `Note: ${c.runtime_note}.` }));
    out.push(tried);
  } else if (c.runtime_note) {
    out.push(h("p", { class: "sub", text: `No live test: ${c.runtime_note}.` }));
  }
  return out;
}

function changeAbout(c, showHow) {
  const list = h("ul", { class: "plain about" });
  if (!showHow && c.how_to_open) list.append(h("li", { text: `Opens from ${c.how_to_open}.` }));
  if (c.scope !== "plate") list.append(h("li", null, "Name in a profile file: ", h("code", { text: c.config_key || c.key })));
  if (c.scope_note) list.append(h("li", { text: sentenceCase(c.scope_note) }));
  if (c.support > 0) list.append(h("li", { text: `The model's confidence: ${Math.round((c.confidence || 0) * 100)}%` }));
  return list;
}

/** The first change is the one to make now, and is shown whole. The ones after
 *  it are for later prints: on a phone they are a line each, opened by a tap. */
function changeNode(c, index, usable, showHow) {
  const first = index === 0;
  const node = h(
    "article",
    { class: first ? "change first" : "change" },
    h("div", { class: "change-head" }, h("span", { class: "change-n", text: `${index + 1}.` }), h("h3", { class: "change-label", text: c.label })),
    deltaNode(c)
  );
  // Never folded away: this is the file saying the change will not help.
  if (c.caution) node.append(h("p", { class: "note" }, h("b", { text: "The file argues against this. " }), c.caution));
  if (c.mind) node.append(h("p", { class: "note mind" }, h("b", { text: "Mind: " }), `${c.mind}.`));
  const detail = changeDetail(c, usable, showHow);
  if (first) {
    node.append(...detail, h("details", { class: "fold" }, h("summary", { text: "About this setting" }), changeAbout(c, showHow)));
  } else {
    const more = h("details", { class: "fold" }, h("summary", { text: "Where it is, and why" }), ...detail, changeAbout(c, showHow));
    more.open = WIDE.matches;
    node.append(more);
  }
  return node;
}

function changesSection(d) {
  const changes = d.changes || [];
  const usable = (d.agreement || {}).usable || 0;
  if (!changes.length) {
    return section(
      "Change in OrcaSlicer",
      null,
      h("p", { class: "empty", text: "No change could be named from this evidence. The checks and the open questions below say what would settle it." })
    );
  }
  // How to get to a tab is said once, at the first change that needs it.
  const seen = new Set();
  const nodes = changes.map((c, i) => {
    const showHow = !seen.has(c.scope);
    seen.add(c.scope);
    return changeNode(c, i, usable, showHow);
  });
  const after =
    changes.length > 1
      ? "Print again after each change. Two at once hide which of them worked."
      : "Print again and compare with this one.";
  return section(
    "Change in OrcaSlicer",
    changes.length > 1 ? "one at a time, in this order" : null,
    ...nodes,
    h("p", { class: "sub after", text: after })
  );
}

/** The numbers this report had to do without, that a person can supply, and
 *  where. Only those still missing now: an old report does not ask for what
 *  has been entered since. */
function guesses(report) {
  const ev = report.evidence || {};
  const cfg = state.cfg || {};
  const out = [];
  const printer = ev.printer && printerByName(ev.printer.name);
  if (ev.printer && ev.printer.ceiling_measured === false && printer && !printer.ceiling_measured) {
    out.push({
      what: `What this hotend melts. ${trimNum(ev.printer.ceiling_mm3_s, 1)} mm³/s was assumed, so the report cannot say whether the flow is too much.`,
      how: "Print OrcaSlicer's max flow rate calibration, and enter the flow where the surface first goes bad.",
      label: "Enter the measured limit",
      href: `#/settings/printer/${encodeURIComponent(printer.name)}`,
    });
  }
  const profile = (ev.sliced_with || {}).filament_profile;
  const known = (cfg.filaments || []).some((f) => profile && profile.toLowerCase().includes(f.name.trim().toLowerCase()));
  if (profile && cfg.filaments && !ev.maker && !known) {
    out.push({
      what: `What the maker of ${profile} says about it. The file has only the range typed into the profile, and no speed.`,
      how: "Copy the nozzle temperature and the top speed from the spool or its data sheet.",
      label: "Enter the maker's figures",
      href: `#/settings/filament/${encodeURIComponent(profile)}`,
    });
  }
  return out;
}

function guessesSection(report) {
  const items = guesses(report);
  if (!items.length) return null;
  const list = h("ul", { class: "checks" });
  for (const g of items) {
    list.append(
      h(
        "li",
        { class: "checkitem ask" },
        h("p", { text: g.what }),
        h("p", { class: "sub", text: g.how }),
        h("p", null, h("a", { class: "btn small", href: g.href, text: g.label }))
      )
    );
  }
  return section("Numbers this report did without", "entered once, used in every report after", list);
}

function checksSection(checks) {
  if (!checks.length) return null;
  const list = h("ol", { class: "checks" });
  for (const c of checks) {
    const head = h("h3", null, c.action);
    if (c.minutes) head.append(h("span", { class: "tag", text: fmtMinutes(c.minutes) }));
    const outcomes = h("dl", { class: "outcomes" });
    if (c.if_so) outcomes.append(h("dt", { text: "If so" }), h("dd", { text: c.if_so }));
    if (c.if_not) outcomes.append(h("dt", { text: "If not" }), h("dd", { text: c.if_not }));
    list.append(h("li", { class: "checkitem" }, head, outcomes));
  }
  return section("Check before you print", "no print needed", list);
}

function ruledOutSection(items, label) {
  if (!items.length) return null;
  const list = h("ul", { class: "plain" });
  for (const r of items) {
    list.append(
      h(
        "li",
        null,
        h("b", { text: label(r.lever) }),
        " ",
        h("span", { class: r.measured ? "tag measured" : "tag", text: r.measured ? "measured from the file" : "the model's reading" }),
        h("span", { class: "sub", text: r.because })
      )
    );
  }
  return section("Ruled out", "do not spend a print on these", list);
}

function testNode(t) {
  const head = h("h3", null, t.name || sentenceCase(words(String(t.id || "").split("@")[0])));
  if (t.minutes) head.append(h("span", { class: "tag", text: `${fmtMinutes(t.minutes)} print` }));
  const node = h("li", { class: "checkitem" }, head);
  if (t.why) node.append(h("p", { class: "why", text: `${sentenceCase(t.why).replace(/\.$/, "")}.` }));
  const apart = (t.separates || []).map(words);
  if (apart.length) node.append(h("p", { class: "sub", text: `Tells apart: ${apart.join(", ")}.` }));
  if (t.how) node.append(h("p", { class: "sub", text: `${t.how}.` }));
  if (t.then) node.append(h("p", { class: "sub", text: `Then ${t.then}.` }));
  if (t.generate) node.append(h("p", { class: "sub", text: "Make the file with:" }), codeLine(t.generate));
  if (t.runtime_scripts) {
    node.append(h("p", { class: "sub", text: "It steps through these while it prints:" }), codeLine(t.runtime_scripts));
  }
  return node;
}

function openSection(report) {
  const d = report.diagnosis || {};
  const apart = d.cannot_tell_apart || [];
  const needed = d.measurements_needed || [];
  const tests = report.recommended_tests || [];
  if (!apart.length && !needed.length && !tests.length) return null;
  const kids = [];
  if (apart.length || needed.length) {
    const list = h("ul", { class: "plain" });
    for (const x of apart) list.append(h("li", null, h("b", { text: "Cannot tell apart: " }), plainIds(x)));
    for (const x of needed) list.append(h("li", null, h("b", { text: "Would settle it: " }), plainIds(x)));
    kids.push(list);
  }
  if (tests.length) {
    kids.push(h("h3", { class: "sublead", text: tests.length === 1 ? "The print that settles it" : "The prints that settle it" }));
    kids.push(h("ol", { class: "checks" }, ...tests.map(testNode)));
  }
  return section("Still open", "what this evidence cannot say", ...kids);
}

function droppedNode(rejected) {
  if (!rejected.length) return null;
  const list = h("ul", { class: "plain" });
  for (const r of rejected) list.append(h("li", null, h("code", { text: r.setting }), h("span", { class: "sub", text: sentenceCase(r.reason) })));
  return h(
    "details",
    { class: "fold" },
    h("summary", { text: `${plural(rejected.length, "suggestion")} from the model left out` }),
    list
  );
}

function findingItem(f) {
  const body = h("div", null, h("p", { text: f.text }));
  if (f.means) body.append(h("p", { class: "means", text: f.means }));
  if (f.advice) body.append(h("p", { class: "do", text: f.advice }));
  return h("li", { class: `finding ${cssToken(f.weight)}` }, body);
}

function findingsSection(findings) {
  if (!findings.length) return null;
  const heavy = findings.filter((f) => f.weight === "high" || f.weight === "medium");
  const main = heavy.length ? heavy : findings;
  const rest = heavy.length ? findings.filter((f) => !heavy.includes(f)) : [];
  const kids = [
    h("p", { class: "sub lead", text: "Read out of the G-code, not judged from a photo. A filled mark weighs most." }),
    h("ul", { class: "findings" }, ...main.map(findingItem)),
  ];
  if (rest.length) {
    const fold = h(
      "details",
      { class: "fold" },
      h("summary", { text: `${rest.length} more, of less weight` }),
      h("ul", { class: "findings" }, ...rest.map(findingItem))
    );
    fold.open = WIDE.matches;
    kids.push(fold);
  }
  return section("What the file shows", "measured", ...kids);
}

function flowSection(ev) {
  const file = ev.file;
  const feats = ((file && file.features) || []).filter((f) => f.flow_max_mm3_s > 0);
  if (!feats.length) return null;
  const flow = file.flow || {};
  const ceiling = Number(flow.ceiling_mm3_s) || 0;
  const top = Math.max(ceiling, ...feats.map((f) => f.flow_max_mm3_s)) * 1.08;
  const pct = (v) => `${Math.max(0, Math.min(100, (v / top) * 100)).toFixed(1)}%`;
  const bars = h("div", { class: "bars" });
  for (const f of feats) {
    const over = ceiling > 0 && f.flow_max_mm3_s > ceiling * 1.001;
    const peak = h("i", { class: "peak" });
    peak.style.width = pct(f.flow_max_mm3_s);
    const fill = h("i", { class: "fill" });
    fill.style.width = pct(Math.min(f.flow_mm3_s, f.flow_max_mm3_s));
    const said = `${f.label}: usually ${trimNum(f.flow_mm3_s, 1)}, at most ${trimNum(f.flow_max_mm3_s, 1)} mm³/s${over ? ", over the limit" : ""}`;
    const track = h("div", { class: over ? "track over" : "track", role: "img", "aria-label": said }, peak, fill);
    if (ceiling > 0) {
      const limit = h("i", { class: "limit" });
      limit.style.left = pct(ceiling);
      track.append(limit);
    }
    const about = [`${fmtPercent(f.share_of_plastic)} of the plastic`];
    if (f.speed_mm_s) about.push(`${trimNum(f.speed_mm_s, 0)} mm/s`);
    const usual = trimNum(f.flow_mm3_s, 1);
    const most = trimNum(f.flow_max_mm3_s, 1);
    bars.append(
      h(
        "div",
        { class: "bar-row" },
        h("div", { class: "bar-name" }, h("span", { text: f.label }), h("span", { class: "sub", text: about.join(" · ") })),
        track,
        h(
          "div",
          { class: "bar-value" },
          h("span", { text: `${usual} usual` }),
          most === usual ? null : h("span", { class: over ? "over" : null, text: `${most} at most` })
        )
      )
    );
  }
  const legend = h(
    "p",
    { class: "legend" },
    h("span", null, h("i"), "usual"),
    h("span", null, h("i", { class: "peak" }), "at most")
  );
  if (ceiling > 0) {
    const assumed = ev.printer && ev.printer.ceiling_measured === false;
    let what = assumed ? "assumed, not measured for this hotend" : "what this hotend melts";
    // With a measured curve the limit moves with the nozzle temperature. The
    // line is drawn where most of the print is made; the count of moves over
    // it, in the findings, holds each move against its own.
    if (flow.ceiling_varies) what = "what this hotend melts at the temperature most of this is printed at";
    legend.append(h("span", null, h("i", { class: "limit" }), `${trimNum(ceiling, 1)} mm³/s, ${what}`));
  }
  return section("Flow, by what was being printed", "mm³/s", bars, legend);
}

function slicedNode(sliced) {
  if (!sliced) return null;
  const rows = sliced.settings || [];
  const lines = [
    sliced.generator,
    sliced.printer_profile && `printer: ${sliced.printer_profile}`,
    sliced.filament_profile && `filament: ${sliced.filament_profile}`,
    sliced.process_profile && `process: ${sliced.process_profile}`,
  ].filter(Boolean);
  if (!rows.length && !lines.length) return null;
  const body = h("tbody");
  for (const s of rows) {
    body.append(h("tr", null, h("th", { scope: "row", text: s.label }), h("td", { text: s.unit ? `${s.value} ${s.unit}` : s.value })));
  }
  const node = h("details", { class: "fold" }, h("summary", { text: rows.length ? `The ${rows.length} settings it was sliced with` : "How it was sliced" }));
  if (lines.length) node.append(h("p", { class: "sub", text: lines.join(" · ") }));
  if (rows.length) node.append(h("table", { class: "settings-table" }, body));
  return node;
}

function fileSection(report) {
  const ev = report.evidence || {};
  const f = ev.file;
  if (!f) return null;
  const facts = h("dl", { class: "facts" });
  const add = (label, value) => {
    if (value) facts.append(h("div", null, h("dt", { text: label }), h("dd", { text: value })));
  };
  const src = ev.source;
  if (src && src.status) {
    const ran = src.print_duration_s ? ` after ${fmtDuration(src.print_duration_s)}` : "";
    add("This attempt", `${STATUS_WORDS[src.status] || sentenceCase(words(src.status))}${ran}`);
  }
  add("Layers", f.layers ? String(f.layers) : "");
  add("Height", f.height_mm ? `${trimNum(f.height_mm, 2)} mm` : "");
  add("Filament", f.filament_mm ? fmtLength(f.filament_mm) : "");
  add("Slicer's estimate", f.est_minutes ? fmtMinutes(f.est_minutes) : "");
  add("Parts on the plate", f.objects ? String(f.objects) : "");
  const between = f.travel && f.travel.between_objects;
  add("Trips between parts", between && between.count ? `${between.count}, ${fmtLength(between.total_mm)}` : "");
  const retraction = f.retraction;
  add("Retractions", retraction && retraction.count ? `${retraction.count} of ${trimNum(retraction.typical_mm, 2)} mm` : "");
  add("File size", fmtBytes(f.bytes));
  // The analyzer's own counts, held against the totals the slicer wrote in
  // the file. That they agree is the reason to believe the other numbers.
  let checked = null;
  if (f.check && f.check.said) {
    checked = f.check.agrees
      ? h("p", { class: "sub checked" }, h("span", { class: "tag measured", text: "checked" }), ` ${sentenceCase(f.check.said)}.`)
      : h("p", { class: "note" }, h("b", { text: "Not verified. " }), `${sentenceCase(f.check.said)}.`);
  }
  return section("The file", null, facts, checked, slicedNode(ev.sliced_with));
}

const BASIS_WORDS = {
  file: "the file's numbers",
  printer: "the printer's own state",
  photo: "the photo",
  notes: "what you wrote",
  prior: "general experience, not this evidence",
};

function causesSection(causes) {
  if (!causes.length) return null;
  const list = h("ul", { class: "plain" });
  for (const c of causes) {
    let tagClass = "tag";
    if (c.basis === "file" || c.basis === "printer") tagClass = "tag measured";
    else if (c.basis === "prior") tagClass = "tag caution";
    list.append(
      h(
        "li",
        null,
        h("b", { text: sentenceCase(words(c.fault)) }),
        " ",
        h("span", { class: "tag", text: `${Math.round((c.confidence || 0) * 100)}%` }),
        " ",
        h("span", { class: tagClass, text: `from ${BASIS_WORDS[c.basis] || "an unstated source"}` }),
        c.evidence ? h("span", { class: "sub", text: sentenceCase(c.evidence) }) : null
      )
    );
  }
  return section("What the model thinks is wrong", "inferred", list);
}

function footNode(report) {
  const d = report.diagnosis || {};
  const ev = report.evidence || {};
  const a = d.agreement || {};
  const text = report.text || d.summary || "";
  const foot = h("footer", { class: "report-foot" });
  // Where the browser will not copy (plain http, as on a home network), the
  // text is put on the page to be selected by hand.
  const byHand = () => {
    let box = foot.querySelector(".copy-by-hand");
    if (!box) {
      box = h("textarea", { class: "copy-by-hand", readonly: true, "aria-label": "The report as text" });
      box.value = text;
      foot.append(box);
    }
    box.focus();
    box.select();
    box.setSelectionRange(0, text.length);
    toast("Could not copy. The text is below the buttons: select it and copy.");
  };
  const copy = copyButton(text, "Copy as text", byHand);
  copy.className = "btn";
  const actions = h("div", { class: "row" }, copy);
  if (typeof navigator.share === "function") {
    const share = h("button", { type: "button", class: "btn", text: "Share" });
    share.addEventListener("click", () => {
      navigator.share({ title: `printlab: ${shortName(report.file)}`, text }).catch(() => {});
    });
    actions.append(share);
  }
  const print = h("button", { type: "button", class: "btn", text: "Print" });
  print.addEventListener("click", () => window.print());
  actions.append(print, h("a", { class: "btn primary", href: "#/", text: "Diagnose another print" }));

  const photos = ev.image_count
    ? `${plural(ev.image_count, "photo")}${ev.images_delivered ? "" : ", not shown to the model"}`
    : "no photos";
  const about = [
    report.id,
    report.model,
    a.usable ? `${plural(a.usable, "answer")} in ${trimNum(report.model_seconds, 1)} s` : "",
    photos,
  ].filter(Boolean);

  const raw = h("details", { class: "fold" }, h("summary", { text: "The evidence behind this report, in full" }));
  raw.addEventListener("toggle", () => {
    if (raw.open && !raw.querySelector("pre")) {
      raw.append(h("pre", { class: "raw", text: JSON.stringify(report.evidence, null, 2) }));
    }
  });
  const remove = h("button", { type: "button", class: "btn quiet danger", text: "Delete this report" });
  remove.addEventListener("click", async () => {
    remove.disabled = true;
    if (await deleteReports([report.id])) go("#/reports");
    remove.disabled = false;
  });
  foot.append(actions, h("p", { class: "sub", text: about.join(" · ") }), raw, h("div", { class: "row" }, remove));
  return foot;
}

function reportNodes(report) {
  const d = report.diagnosis || {};
  const ev = report.evidence || {};
  const label = labeller(report);
  const todo = h(
    "div",
    { class: "col" },
    changesSection(d),
    checksSection(d.checks || []),
    guessesSection(report),
    ruledOutSection(d.ruled_out || [], label),
    lookUp(openSection(report))
  );
  const dropped = droppedNode(d.rejected || []);
  if (dropped) todo.append(h("section", null, dropped));
  const why = h(
    "div",
    { class: "col" },
    findingsSection(ev.findings || []),
    lookUp(flowSection(ev)),
    lookUp(fileSection(report)),
    lookUp(causesSection(d.causes || []))
  );
  return [verdictNode(report), todo, why, footNode(report)];
}

// ---------------------------------------------------------------------------
// the list of reports, and the method
// ---------------------------------------------------------------------------

const REPORTS_PAGE = 30;
/** Most the service lists or deletes in one request. */
const REPORTS_MOST = 100;

/** What a row says: the fault, a line of the verdict, the first change, and
 *  which print it was. */
function reportBody(r) {
  const also = (r.also || []).map(words);
  const title = h("b", null, sentenceCase(words(r.primary)) || "No verdict");
  if (also.length) title.append(h("span", { class: "also", text: `, ${also.slice(0, 2).join(", ")}` }));
  const out = [title];
  if (r.headline) out.push(h("span", { class: "said", text: r.headline }));
  const c = r.first_change;
  if (c && c.label) {
    const to = c.value !== null && c.value !== undefined ? trimNum(c.value) : c.value_text;
    const line = h("span", null, `${c.label}: `);
    if (to && c.current && c.current !== "unknown") line.append(`${c.current} → `);
    line.append(h("span", { class: "to", text: to ? `${to}${c.unit ? ` ${c.unit}` : ""}` : "change it" }));
    if (r.changes > 1) line.append(`, and ${r.changes - 1} more`);
    out.push(line);
  }
  const about = [
    shortName(r.file),
    r.printer ? printerLabel(r.printer) : "",
    fmtWhen(r.at),
    r.usable > 1 ? `${r.votes} of ${r.usable} answers agree` : "",
  ].filter(Boolean);
  out.push(h("span", { class: "sub", text: about.join(" · ") }));
  return out;
}

/** A printer that has since been removed from the settings keeps its name. */
function printerLabel(name) {
  const printer = printerByName(name);
  return printer ? printer.label || printer.name : name;
}

function reportRow(r) {
  const L = state.list;
  if (!L.picking) return h("a", { class: "reportrow", href: `#/report/${encodeURIComponent(r.id)}` }, ...reportBody(r));
  const on = L.picked.has(r.id);
  const box = h("input", { type: "checkbox", value: r.id });
  box.checked = on;
  return h("label", { class: on ? "reportrow picking picked" : "reportrow picking" }, box, h("span", { class: "reportrow-body" }, ...reportBody(r)));
}

const reportsHash = () => {
  const L = state.list;
  const params = new URLSearchParams();
  if (L.q) params.set("q", L.q);
  if (L.printer !== null) params.set("printer", L.printer);
  const text = params.toString();
  return text ? `#/reports?${text}` : "#/reports";
};

function enterReports() {
  const L = state.list;
  const { q, printer } = state.route;
  const same = L.drawn && L.q === q && L.printer === printer;
  L.q = q;
  L.printer = printer;
  $("reports-search").value = q;
  $("reports-printer").dataset.editing = "false";
  if (same) {
    renderReports();
    // What is on the screen stays there while it is brought up to date.
    if (L.stale || L.rows.length <= REPORTS_MOST) loadReports({ quiet: true });
  } else {
    stopPicking();
    loadReports();
  }
}

/** Read the list: from the start, or the next page of it. `quiet` reads again
 *  as many as are shown, without taking them away first. */
async function loadReports({ append = false, quiet = false } = {}) {
  const L = state.list;
  const token = ++L.token;
  const fromMore = append && document.activeElement === $("reports-more");
  const params = new URLSearchParams({
    limit: String(quiet ? Math.min(REPORTS_MOST, Math.max(REPORTS_PAGE, L.rows.length)) : REPORTS_PAGE),
    offset: String(append ? L.rows.length : 0),
    tz: String(-new Date().getTimezoneOffset()),
  });
  if (L.q) params.set("q", L.q);
  if (L.printer !== null) params.set("printer", L.printer);
  L.loading = true;
  L.error = null;
  if (append) renderReports();
  else if (!quiet && !L.drawn) $("reports").replaceChildren(...skeletons(3));
  else if (!quiet) $("reports-count").textContent = "Searching…";
  try {
    const body = await api(`/api/reports?${params}`);
    if (token !== L.token) return; // a newer question has replaced this one
    const rows = body.reports || [];
    // Paged by position: a report that came in between two pages moves the
    // rest down by one, and its neighbour would be listed twice.
    const have = new Set(L.rows.map((r) => r.id));
    L.rows = append ? L.rows.concat(rows.filter((r) => !have.has(r.id))) : rows;
    L.total = body.total === undefined ? L.rows.length : body.total;
    L.all = body.all === undefined ? L.rows.length : body.all;
    L.printers = body.printers || [];
    L.recording = body.recording;
    L.more = Boolean(body.has_more);
    L.drawn = true;
    L.stale = false;
  } catch (e) {
    if (token !== L.token) return;
    L.error = e.message;
  }
  L.loading = false;
  renderReports();
  if (fromMore && !$("reports-more").hidden) $("reports-more").focus({ preventScroll: true });
}

function renderReports() {
  const L = state.list;
  const box = $("reports");
  const none = L.drawn && !L.all && !L.q && L.printer === null;
  $("reports-find").hidden = !L.drawn || none;
  $("reports-head").hidden = !L.drawn || none;
  $("reports-more").hidden = !L.more || Boolean(L.error);
  $("reports-more").disabled = L.loading;
  $("reports-more").textContent = L.loading ? "Reading…" : "Show more";
  if (L.drawn) {
    $("reports-note").textContent = L.recording
      ? "Every diagnosis is kept here until you delete it."
      : "Reports are not being kept: these last until the service restarts.";
  }
  if (L.error) {
    // The rows already read are still true. A first read that failed has none.
    box.replaceChildren(problemBox(L.error, () => loadReports()), ...L.rows.map(reportRow));
  } else if (none) {
    box.replaceChildren(
      h(
        "div",
        { class: "empty" },
        h("p", { text: "No reports yet. The first diagnosis you run is kept here." }),
        h("a", { class: "btn small", href: "#/", text: "Start one" })
      )
    );
  } else if (!L.rows.length) {
    const clear = h("button", { type: "button", class: "btn small", text: "Show all reports" });
    clear.addEventListener("click", () => go("#/reports"));
    box.replaceChildren(h("div", { class: "empty" }, h("p", { text: "No report matches." }), clear));
  } else {
    box.replaceChildren(...L.rows.map(reportRow));
  }
  renderPrinterFilter();
  const many = (n) => n.toLocaleString();
  const narrowed = L.q || L.printer !== null;
  const reports = `${many(L.total)} ${L.total === 1 ? "report" : "reports"}`;
  let count = narrowed ? `${reports} of ${many(L.all)}` : reports;
  if (L.rows.length < L.total) count = `The newest ${many(L.rows.length)} of ${reports}${narrowed ? " that match" : ""}`;
  $("reports-count").textContent = count;
  $("reports-select").hidden = !L.rows.length && !L.picking;
  renderPicking();
}

/** Every printer with a report that matches the words, and the chosen one
 *  whether or not it has any. */
function renderPrinterFilter() {
  const L = state.list;
  const field = $("reports-printer");
  const list = L.printers.slice();
  if (L.printer !== null && !list.some((p) => p.name === L.printer)) list.push({ name: L.printer, count: 0 });
  const matching = L.printers.reduce((n, p) => n + p.count, 0);
  const choices = [{ input: "all printers", filter: "all", label: `All printers (${matching.toLocaleString()})` }];
  // The input holds a friendly, unique label; the option carries the actual
  // filter value. Printer names are unique, so they can disambiguate labels.
  const used = new Set(["all printers", "no printer"]);
  for (const p of list) {
    const name = p.name === "" ? "No printer" : printerLabel(p.name);
    let input = p.name === "" ? "no printer" : String(name);
    if (p.name && used.has(input.toLowerCase())) input = `${input} [${p.name}]`;
    if (p.name) used.add(input.toLowerCase());
    choices.push({ input, filter: `=${p.name}`, label: `${name} (${p.count.toLocaleString()})` });
  }
  const selected = L.printer === null ? "all" : `=${L.printer}`;
  const current = choices.find((choice) => choice.filter === selected) || choices[0];
  // A background refresh must not replace a query being typed.
  if (field.dataset.editing !== "true") field.value = current.input;
  $("reports-printer-list").replaceChildren(
    ...choices.map((choice) =>
      h("option", { value: choice.input, label: choice.label, "data-filter": choice.filter })
    )
  );
}

function renderPicking() {
  const L = state.list;
  const n = L.picked.size;
  $("reports-bar").hidden = !L.picking;
  $("reports-select").textContent = L.picking ? "Done" : "Select";
  $("reports-select").setAttribute("aria-pressed", String(L.picking));
  $("reports-delete").disabled = !n;
  $("reports-delete").textContent = n ? `Delete ${n}` : "Delete";
  $("reports-picked").textContent = n ? `${plural(n, "report")} selected` : "Tap the reports to delete.";
}

function stopPicking() {
  state.list.picking = false;
  state.list.picked.clear();
}

/** Ask, delete, and take them out of everything the page still holds. */
async function deleteReports(ids) {
  const one = ids.length === 1;
  const yes = await confirmAsk({
    title: one ? "Delete this report?" : `Delete ${ids.length} reports?`,
    text: `${one ? "It is" : "They are"} removed from the service for good, with any photos saved beside ${one ? "it" : "them"}. This cannot be undone.`,
    yes: one ? "Delete" : `Delete ${ids.length}`,
  });
  if (!yes) return false;
  $("reports-delete").disabled = true;
  $("reports-picked").textContent = "Deleting…";
  try {
    if (one) await api(`/api/reports/${encodeURIComponent(ids[0])}`, { method: "DELETE" });
    else await postJson("/api/reports/delete", { ids });
  } catch (e) {
    // Gone already, from another device: that is what was asked for.
    if (!(one && e.status === 404)) {
      toast(sentenceCase(e.message));
      return false;
    }
  }
  const L = state.list;
  const gone = new Set(ids);
  for (const id of ids) state.reports.delete(id);
  const before = L.rows.length;
  L.rows = L.rows.filter((r) => !gone.has(r.id));
  L.total -= before - L.rows.length;
  L.all -= before - L.rows.length;
  L.stale = true;
  toast(one ? "Deleted." : `${ids.length} reports deleted.`);
  return true;
}

function wireReports() {
  const L = state.list;
  const printer = $("reports-printer");
  const ask = () => {
    L.q = $("reports-search").value.trim();
    stopPicking();
    // The address carries the question, so that Back and a reload keep it, and
    // each letter typed is not a page to go back through.
    history.replaceState(null, "", reportsHash());
    state.route = parseRoute();
    loadReports();
  };
  const choosePrinter = () => {
    const option = Array.from($("reports-printer-list").options).find((one) => one.value === printer.value);
    printer.dataset.editing = "false";
    if (!option) {
      renderPrinterFilter();
      return false;
    }
    const value = option.dataset.filter;
    if (!value) {
      renderPrinterFilter();
      return false;
    }
    const next = value === "all" ? null : value.slice(1);
    if (L.printer === next) {
      renderPrinterFilter();
      return true;
    }
    L.printer = next;
    ask();
    return true;
  };
  $("reports-search").addEventListener("input", debounce(ask, 250));
  printer.addEventListener("input", () => {
    printer.dataset.editing = "true";
  });
  printer.addEventListener("change", choosePrinter);
  printer.addEventListener("keydown", (ev) => {
    if (ev.key !== "Enter") return;
    ev.preventDefault();
    choosePrinter();
  });
  $("reports-find").addEventListener("submit", (ev) => {
    ev.preventDefault();
    $("reports-search").blur();
  });
  $("reports-more").addEventListener("click", () => loadReports({ append: true }));
  $("reports-select").addEventListener("click", () => {
    if (L.picking) stopPicking();
    else L.picking = true;
    renderReports();
  });
  $("reports-cancel").addEventListener("click", () => {
    stopPicking();
    renderReports();
    $("reports-select").focus();
  });
  $("reports").addEventListener("change", (ev) => {
    const box = ev.target;
    if (box.type !== "checkbox") return;
    if (box.checked && L.picked.size >= REPORTS_MOST) {
      box.checked = false;
      toast(`${REPORTS_MOST} at a time.`);
      return;
    }
    if (box.checked) L.picked.add(box.value);
    else L.picked.delete(box.value);
    box.closest(".reportrow").classList.toggle("picked", box.checked);
    renderPicking();
  });
  $("reports-delete").addEventListener("click", async () => {
    if (!(await deleteReports([...L.picked]))) {
      renderPicking();
      return;
    }
    stopPicking();
    renderReports();
    $("reports-select").focus();
    loadReports({ quiet: true });
  });
}

let methodShown = false;

async function enterMethod() {
  if (methodShown) return;
  const list = $("method");
  const old = document.querySelector("#view-method .empty");
  if (old) old.remove();
  let body;
  try {
    body = await api("/api/method");
  } catch (e) {
    if (state.route.view === "method") list.before(problemBox(e.message, enterMethod));
    return;
  }
  list.replaceChildren();
  for (const rule of body.principles || []) {
    const item = h("div", null, h("h2", { text: rule.title }), h("p", { text: rule.rule }));
    if (rule.example) item.append(h("p", { class: "case", text: rule.example }));
    list.append(h("li", { id: `rule-${cssToken(rule.id)}` }, item));
  }
  methodShown = true;
}

// ---------------------------------------------------------------------------
// settings
// ---------------------------------------------------------------------------

function settingsMsg(text, kind) {
  $("s-msg").textContent = text || "";
  $("s-msg").className = `actionbar-text ${kind || ""}`.trim();
}

function markDirty(dirty) {
  state.settings.dirty = dirty;
  $("s-save").disabled = !dirty;
  $("s-cancel").disabled = !dirty;
  if (dirty) settingsMsg("Not saved yet.");
  renderNotice();
}

async function enterSettings() {
  const { kind, name } = state.route;
  // A draft that was left for another tab is still here, untouched.
  if (!(state.settings.loaded && state.settings.dirty)) await loadSettings();
  if (state.route.view !== "settings" || !state.settings.loaded || !kind) return;
  if (kind === "printer") {
    const row = [...$("s-printers").querySelectorAll(".printer")].find((r) => r.dataset.original === name);
    if (!row) return;
    row.open = true;
    openAt(row, row.querySelector(".p-ceiling"));
  } else if (kind === "filament") {
    const covers = (r) => {
      const has = r.querySelector(".f-name").value.trim().toLowerCase();
      return has && name.toLowerCase().includes(has);
    };
    let row = [...$("s-filaments").querySelectorAll(".filament")].find(covers);
    if (!row) {
      row = filamentRow({ name });
      $("s-filaments").append(row);
      renderNoFilaments();
      markDirty(true);
    }
    openAt(row, row.querySelector(".f-temp"));
  }
}

/** Bring an entry to the middle of the screen, clear of the bars, and put the
 *  cursor in the field it was opened for. */
function openAt(row, field) {
  field.focus({ preventScroll: true });
  field.scrollIntoView({ block: "center" });
}

async function loadSettings() {
  settingsMsg("");
  let s;
  try {
    s = await api("/api/settings");
  } catch (e) {
    settingsMsg(sentenceCase(e.message), "err");
    return false;
  }
  state.settings = { loaded: true, dirty: false, keyAction: "keep", data: s };
  $("s-base").value = s.llm.base_url || "";
  $("s-model").value = s.llm.model || "";
  $("s-key").value = "";
  $("s-samples").value = s.llm.samples;
  $("s-temp").value = s.llm.temperature;
  $("s-timeout").value = s.llm.timeout_secs;
  $("s-tokens").value = s.llm.max_output_tokens;
  $("s-images").checked = Boolean(s.llm.send_images);
  $("s-schema").checked = Boolean(s.llm.json_schema);
  $("s-notes").value = s.llm.notes || "";
  $("s-llm-result").textContent = "";
  $("s-llm-result").className = "result";
  renderEndpoint();
  renderKeyState();
  const host = $("s-printers");
  host.replaceChildren(...(s.printers || []).map((p) => printerRow(p, false)));
  renderNoPrinters();
  $("s-filaments").replaceChildren(...(s.filaments || []).map(filamentRow));
  renderNoFilaments();
  renderAbout(s);
  markDirty(false);
  return true;
}

function renderEndpoint() {
  const base = $("s-base").value.trim().replace(/\/+$/, "");
  let url = "nowhere yet";
  if (base.endsWith("/responses")) url = base;
  else if (base.endsWith("/v1")) url = `${base}/responses`;
  else if (base) url = `${base}/v1/responses`;
  $("s-endpoint").textContent = url;
}

function renderKeyState() {
  const S = state.settings;
  const saved = Boolean(S.data && S.data.llm.api_key_set);
  let text;
  if (S.keyAction === "clear") text = "The saved key is removed when you save.";
  else if ($("s-key").value) text = saved ? "This replaces the saved key when you save." : "Kept on the server once you save.";
  else if (saved) text = "A key is saved on the server. It is never sent back to a browser.";
  else text = "No key is saved. Most local model servers need none.";
  $("s-key-state").textContent = text;
  $("s-key-clear").hidden = !saved || S.keyAction === "clear";
  $("s-key").placeholder = saved && S.keyAction !== "clear" ? "saved; type to replace it" : "";
}

const SOURCE_NAMES = {
  printers: "the printers",
  filaments: "the filaments",
  "llm.base_url": "base URL",
  "llm.model": "model",
  "llm.api_key": "API key",
  "llm.samples": "answers per diagnosis",
  "llm.temperature": "temperature",
  "llm.timeout_secs": "timeout",
  "llm.send_images": "photos to the model",
  "llm.json_schema": "JSON schema",
  "llm.notes": "notes",
  "web.bind": "address",
  "web.record_path": "record file",
};

function renderAbout(s) {
  const list = $("s-about");
  list.replaceChildren();
  const add = (label, value) => list.append(h("div", null, h("dt", { text: label }), h("dd", { text: value })));
  add("Version", s.version || "unknown");
  add("Reports are kept in", (s.web && s.web.record_path) || "nowhere: the record is switched off");
  add("Settings saved from this page go to", s.overlay_path || "data/settings.json");
  if (s.config_file) add("Config file", s.config_file);
  // Where each value comes from. What the environment or a file sets comes
  // back after a reset; what was saved here does not.
  const by = new Map();
  for (const [path, source] of Object.entries(s.provenance || {})) {
    if (source === "default" || !SOURCE_NAMES[path]) continue;
    by.set(source, [...(by.get(source) || []), SOURCE_NAMES[path]]);
  }
  for (const [source, names] of by) add(`Set by: ${source}`, names.join(", "));
}

// --- the printers in the settings form ------------------------------------

let printerRows = 0;

/** The flat hotend limit set for a printer, or null. A service from before
 *  `ceiling_set` existed says only whether its limit was measured. */
function typedCeiling(p) {
  if (p.ceiling_set !== undefined) return p.ceiling_set === null ? null : p.ceiling_set;
  return p.ceiling_measured ? p.ceiling_mm3_s : null;
}

function printerRow(p, isNew) {
  const row = $("tpl-printer").content.firstElementChild.cloneNode(true);
  const q = (sel) => row.querySelector(sel);
  // Help text is tied to its field by id, and a template has none of its own.
  printerRows += 1;
  for (const [field, help] of [
    [".p-name", ".p-name-help"],
    [".p-key", ".p-key-help"],
  ]) {
    const id = `${help.slice(1)}-${printerRows}`;
    q(help).id = id;
    q(field).setAttribute("aria-describedby", id);
  }
  row.dataset.original = isNew ? "" : p.name;
  row.dataset.url = isNew ? "" : p.url || "";
  row.dataset.diameter = String(p.filament_diameter_mm || 1.75);
  row.dataset.keySaved = p.api_key_set ? "yes" : "";
  row.dataset.keyClear = "";
  row.dataset.curveClear = "";
  q(".p-name").value = p.name || "";
  q(".p-label").value = p.label && p.label !== p.name ? p.label : "";
  q(".p-url").value = p.url || "";
  q(".p-nozzle").value = p.nozzle_mm === undefined ? 0.4 : p.nozzle_mm;
  q(".p-layer").value = p.layer_height_mm === undefined ? 0.2 : p.layer_height_mm;
  // The field holds the one number set for this printer. A printer with only
  // a measured curve has none, and the curve is what its prints are held to.
  q(".p-ceiling").value = typedCeiling(p) === null ? "" : typedCeiling(p);
  if (typedCeiling(p) === null) {
    if (p.ceiling_curve_points) q(".p-ceiling").placeholder = "from the curve";
    else if (p.ceiling_mm3_s) q(".p-ceiling").placeholder = `assumed ${trimNum(p.ceiling_mm3_s, 1)}`;
  }
  q(".p-root").value = p.gcodes_root || "";
  q(".p-start").checked = Boolean(p.allow_print_start);
  if (p.ceiling_curve_points) {
    q(".p-curve").hidden = false;
    q(".p-curve-text").textContent = `A measured curve of ${plural(p.ceiling_curve_points, "point")}, from temperature to flow, is set for this printer, and its prints are held to it. Saving keeps it.`;
  }
  row.open = Boolean(isNew);
  syncPrinterRow(row);
  return row;
}

function syncPrinterRow(row) {
  const q = (sel) => row.querySelector(sel);
  const name = q(".p-name").value.trim();
  q(".printer-title").textContent = q(".p-label").value.trim() || name || "New printer";
  q(".printer-sub").textContent = q(".p-url").value.trim() || "no address yet";
  const health = row.dataset.original ? state.health[row.dataset.original] : null;
  q(".dot").className = `dot ${row.dataset.original ? healthClass(health) : ""}`.trim();
  q(".p-health").textContent = row.dataset.original ? `${healthWords(health)}:` : "";
  const saved = row.dataset.keySaved === "yes";
  const renamed = saved && row.dataset.original !== name;
  // A saved key goes only to the address it was saved for.
  const tidy = (u) => String(u || "").trim().replace(/\/+$/, "").toLowerCase();
  const moved = saved && !renamed && tidy(row.dataset.url) !== tidy(tidyPrinterUrl(q(".p-url").value));
  let help = "Only if Moonraker asks for one.";
  if (row.dataset.keyClear) help = "The saved key is removed when you save.";
  else if (renamed && !q(".p-key").value) help = "A renamed printer is a new one to the service: type its key again.";
  else if (moved && !q(".p-key").value) help = "The saved key is only sent to the address it was saved for: type it again for this one.";
  else if (saved) help = "A key is saved. It is never sent back to a browser.";
  q(".p-key-help").textContent = help;
  const kept = saved && !row.dataset.keyClear && !renamed && !moved;
  q(".p-key").placeholder = kept ? "saved; type to replace it" : "";
  q(".p-key-clear").hidden = !kept;
}

function renderNoPrinters() {
  const host = $("s-printers");
  const note = host.querySelector(".empty");
  if (note) note.remove();
  if (!host.querySelector(".printer")) {
    host.append(h("p", { class: "empty", text: "No printers yet. Add the one whose prints you want to look at." }));
  }
}

function filamentRow(f) {
  const row = $("tpl-filament").content.firstElementChild.cloneNode(true);
  row.querySelector(".f-name").value = f.name || "";
  row.querySelector(".f-temp").value = f.nozzle_temp_c || "";
  row.querySelector(".f-speed").value = f.max_speed_mm_s || "";
  return row;
}

function renderNoFilaments() {
  const host = $("s-filaments");
  const note = host.querySelector(".empty");
  if (note) note.remove();
  if (!host.querySelector(".filament")) {
    host.append(h("p", { class: "empty", text: "None yet. Reports go by the temperature range in the slicer's profile." }));
  }
}

/** The filaments as the form has them, or the first thing wrong with them. */
function collectFilaments() {
  const out = [];
  for (const row of $("s-filaments").querySelectorAll(".filament")) {
    const field = (sel) => row.querySelector(sel);
    const name = field(".f-name").value.trim();
    if (!name) return { problem: "Give the filament the name its profile has in the slicer.", row, field: field(".f-name") };
    if (out.some((f) => f.name.toLowerCase() === name.toLowerCase())) {
      return { problem: `Two filaments are named ${name}.`, row, field: field(".f-name") };
    }
    const one = { name };
    for (const [sel, key, min, max, says] of [
      [".f-temp", "nozzle_temp_c", 150, 500, "the nozzle temperature is between 150 and 500 °C."],
      [".f-speed", "max_speed_mm_s", 1, 2000, "the top speed is between 1 and 2000 mm/s."],
    ]) {
      const text = field(sel).value.trim();
      const n = Number(text);
      if (unreadable(field(sel)) || (text && !(n >= min && n <= max))) return { problem: `${name}: ${says}`, row, field: field(sel) };
      if (text) one[key] = n;
    }
    out.push(one);
  }
  return { filaments: out };
}

/** `Voron 2.4` as a name the service takes: `voron-2-4`. */
const slug = (text) =>
  String(text || "")
    .toLowerCase()
    .replace(/[^a-z0-9]+/g, "-")
    .replace(/^-+|-+$/g, "");

/** A bare host typed on a phone becomes an address: Moonraker listens on 7125. */
function tidyPrinterUrl(text) {
  const t = String(text || "").trim();
  if (!t || /^https?:\/\//i.test(t)) return t;
  const host = t.replace(/\/+$/, "");
  return /:\d+$/.test(host) ? `http://${host}` : `http://${host}:7125`;
}

function tidyBaseUrl(text) {
  const t = String(text || "").trim();
  return !t || /^https?:\/\//i.test(t) ? t : `http://${t}`;
}

async function testPrinter(row) {
  const out = row.querySelector(".p-result");
  const btn = row.querySelector(".p-test");
  out.className = "result p-result";
  out.textContent = "Asking the printer…";
  btn.disabled = true;
  try {
    const body = await postJson("/api/settings/test/printer", {
      url: row.querySelector(".p-url").value.trim(),
      api_key: row.querySelector(".p-key").value || null,
    });
    if (body.ok) {
      const files = body.gcode_files === undefined ? "" : ` It has ${plural(body.gcode_files, "G-code file")}.`;
      out.textContent = `Reachable, and Klipper is ${words(body.klippy_state) || "ready"}.${files}`;
      out.classList.add("ok");
    } else {
      out.textContent = sentenceCase(body.problem || "It did not answer.");
      out.classList.add("err");
    }
  } catch (e) {
    out.textContent = sentenceCase(e.message);
    out.classList.add("err");
  }
  btn.disabled = false;
}

async function testModel() {
  const out = $("s-llm-result");
  out.className = "result";
  out.textContent = "Asking the endpoint…";
  $("s-test-llm").disabled = true;
  try {
    const model = $("s-model").value.trim();
    const body = await postJson("/api/settings/test/llm", {
      base_url: $("s-base").value.trim(),
      api_key: $("s-key").value || null,
      model: model || null,
    });
    const offered = body.models || [];
    const some = offered.slice(0, 8).join(", ") + (body.count > 8 ? ", and more" : "");
    if (body.ok) {
      out.textContent = model
        ? `Reachable, and it offers ${model}.`
        : `Reachable. It offers ${plural(body.count || 0, "model")}${some ? `: ${some}` : ""}.`;
      out.classList.add("ok");
    } else {
      const problem = sentenceCase(body.problem || "The endpoint did not answer.");
      out.textContent = some ? `${problem}. It offers: ${some}.` : problem;
      out.classList.add("err");
    }
    // Offer what the server has, so the name is picked and not typed from
    // memory: that is where "model not found" usually starts.
    $("s-model-list").replaceChildren(...offered.map((m) => h("option", { value: m })));
  } catch (e) {
    out.textContent = sentenceCase(e.message);
    out.classList.add("err");
  }
  $("s-test-llm").disabled = false;
}

/** The printers as the form has them, or the first thing wrong with them. */
function collectPrinters() {
  const out = [];
  const seen = new Set();
  for (const row of $("s-printers").querySelectorAll(".printer")) {
    const val = (sel) => row.querySelector(sel).value.trim();
    const fail = (problem, sel) => ({ problem, row, field: row.querySelector(sel) });
    const name = val(".p-name");
    const url = val(".p-url");
    if (!name) return fail("Give every printer a name.", ".p-name");
    if (!/^[a-z0-9-]+$/.test(name)) return fail(`“${name}” cannot be a name: small letters, digits and hyphens only.`, ".p-name");
    if (seen.has(name)) return fail(`Two printers are named ${name}.`, ".p-name");
    seen.add(name);
    if (!/^https?:\/\/[^/\s]+/i.test(url)) return fail(`${name} needs an address, like http://192.168.1.50:7125`, ".p-url");
    const nozzle = Number(val(".p-nozzle"));
    const layer = Number(val(".p-layer"));
    const ceiling = val(".p-ceiling");
    if (!(nozzle > 0 && nozzle <= 2)) return fail(`${name}: the nozzle is between 0.1 and 2 mm.`, ".p-nozzle");
    if (!(layer > 0 && layer <= 1)) return fail(`${name}: the layer height is between 0.02 and 1 mm.`, ".p-layer");
    if (unreadable(row.querySelector(".p-ceiling")) || (ceiling && !(Number(ceiling) > 0))) {
      return fail(`${name}: the hotend limit is a flow, in mm³/s.`, ".p-ceiling");
    }
    const printer = {
      name,
      label: val(".p-label") || null,
      url,
      gcodes_root: val(".p-root"),
      nozzle_mm: nozzle,
      layer_height_mm: layer,
      filament_diameter_mm: Number(row.dataset.diameter) || 1.75,
      max_volumetric_speed_mm3_s: ceiling ? Number(ceiling) : null,
      allow_print_start: row.querySelector(".p-start").checked,
    };
    // A key is sent only when it was typed, or as "" to remove the saved one.
    // Left out, the service keeps what it has.
    const key = row.querySelector(".p-key").value;
    if (key) printer.api_key = key;
    else if (row.dataset.keyClear) printer.api_key = "";
    out.push(printer);
  }
  return { printers: out };
}

/** The same shape as collectPrinters makes, from what the service sent. */
function savedPrinters(s) {
  return (s.printers || []).map((p) => ({
    name: p.name,
    label: p.label && p.label !== p.name ? p.label : null,
    url: p.url,
    gcodes_root: p.gcodes_root || "",
    nozzle_mm: p.nozzle_mm,
    layer_height_mm: p.layer_height_mm,
    filament_diameter_mm: p.filament_diameter_mm || 1.75,
    max_volumetric_speed_mm3_s: typedCeiling(p),
    allow_print_start: Boolean(p.allow_print_start),
  }));
}

/** The same shape as collectFilaments makes, from what the service sent. */
function savedFilaments(s) {
  return (s.filaments || []).map((f) => {
    const one = { name: f.name };
    for (const key of ["nozzle_temp_c", "max_speed_mm_s"]) if (f[key]) one[key] = f[key];
    return one;
  });
}

/** True when a number field holds text the browser could not read as one. */
const unreadable = (field) => Boolean(field.validity && field.validity.badInput);

/** The model's numbers as typed, or the first one that cannot be saved. An
 *  empty field keeps what is saved. */
function readNumbers() {
  const rules = [
    { id: "s-samples", key: "samples", min: 1, max: 9, whole: true, name: "Answers per diagnosis" },
    { id: "s-temp", key: "temperature", min: 0, max: 2, whole: false, name: "Temperature" },
    { id: "s-timeout", key: "timeout_secs", min: 10, max: 1800, whole: true, name: "The timeout" },
    { id: "s-tokens", key: "max_output_tokens", min: 500, max: 65536, whole: true, name: "The longest answer" },
  ];
  const out = {};
  for (const r of rules) {
    const field = $(r.id);
    const kind = r.whole ? "a whole number" : "a number";
    const wrong = { problem: `${r.name} is ${kind} from ${r.min} to ${r.max}.`, field };
    // A number field gives back "" for text it cannot read, such as "1e":
    // that is a mistake to point at, not a field left empty.
    if (unreadable(field)) return wrong;
    const raw = field.value.trim();
    if (raw === "") continue;
    const n = Number(raw);
    if (!Number.isFinite(n) || (r.whole && !Number.isInteger(n)) || n < r.min || n > r.max) return wrong;
    out[r.key] = n;
  }
  return { numbers: out };
}

/** Text as it is compared: a field gives back LF where a file may have CRLF,
 *  and spaces at either end are not a change. */
const sameText = (a, b) =>
  String(a || "").replace(/\r\n?/g, "\n").trim() === String(b || "").replace(/\r\n?/g, "\n").trim();

/** Only what was changed is sent. A value that came from the environment or
 *  the config file and was not touched stays theirs: saving the model name
 *  must not pin the address as well. */
function settingsPatch(printers, numbers, filaments) {
  const was = state.settings.data;
  const patch = {};
  if (JSON.stringify(printers) !== JSON.stringify(savedPrinters(was))) patch.printers = printers;
  const bare = [...$("s-printers").querySelectorAll(".printer")]
    .filter((row) => row.dataset.curveClear)
    .map((row) => row.querySelector(".p-name").value.trim());
  if (bare.length) Object.assign(patch, { printers, clear_curves: bare });
  if (JSON.stringify(filaments) !== JSON.stringify(savedFilaments(was))) patch.filaments = filaments;
  const llm = {};
  const put = (key, now, before) => {
    if (now !== before) llm[key] = now;
  };
  const putText = (key, now, before) => {
    if (!sameText(now, before)) llm[key] = String(now).trim();
  };
  putText("base_url", $("s-base").value, was.llm.base_url);
  putText("model", $("s-model").value, was.llm.model);
  for (const key of ["samples", "temperature", "timeout_secs", "max_output_tokens"]) {
    if (key in numbers) put(key, numbers[key], was.llm[key]);
  }
  put("send_images", $("s-images").checked, Boolean(was.llm.send_images));
  put("json_schema", $("s-schema").checked, Boolean(was.llm.json_schema));
  putText("notes", $("s-notes").value, was.llm.notes);
  if ($("s-key").value) llm.api_key = $("s-key").value;
  else if (state.settings.keyAction === "clear") llm.api_key = "";
  if (Object.keys(llm).length) patch.llm = llm;
  return patch;
}

async function saveSettings() {
  if (!state.settings.loaded) return;
  const got = collectPrinters();
  if (got.problem) {
    settingsMsg(got.problem, "err");
    got.row.open = true;
    got.field.focus();
    return;
  }
  const spools = collectFilaments();
  if (spools.problem) {
    settingsMsg(spools.problem, "err");
    spools.field.focus();
    return;
  }
  const typed = readNumbers();
  if (typed.problem) {
    settingsMsg(typed.problem, "err");
    typed.field.closest("details").open = true;
    typed.field.focus();
    return;
  }
  const patch = settingsPatch(got.printers, typed.numbers, spools.filaments);
  if (!Object.keys(patch).length) {
    markDirty(false);
    settingsMsg("Nothing was changed.");
    return;
  }
  $("s-save").disabled = true;
  settingsMsg("Saving…");
  try {
    await postJson("/api/settings", patch);
  } catch (e) {
    settingsMsg(sentenceCase(e.message), "err");
    $("s-save").disabled = false;
    return;
  }
  await reloadConfig();
  await loadSettings();
  settingsMsg("Saved. In force now, no restart needed.", "ok");
}

async function resetSettings() {
  const yes = await confirmAsk({
    title: "Reset the settings?",
    text: "Everything saved from this page is deleted, and the service goes back to its config file and environment.",
    yes: "Reset",
  });
  if (!yes) return;
  try {
    await api("/api/settings/reset", { method: "POST" });
  } catch (e) {
    settingsMsg(sentenceCase(e.message), "err");
    return;
  }
  await reloadConfig();
  await loadSettings();
  settingsMsg("Reset. Running on the config file and environment again.", "ok");
}

// ---------------------------------------------------------------------------
// wiring
// ---------------------------------------------------------------------------

function debounce(fn, ms) {
  let timer = null;
  return (...args) => {
    clearTimeout(timer);
    timer = setTimeout(() => fn(...args), ms);
  };
}

function wireCompose() {
  $("compose").addEventListener("submit", (ev) => {
    ev.preventDefault();
    if (!state.pick || $("diagnose").disabled) return;
    submit(buildRequest(), state.draft);
  });

  // which printer
  const dialog = $("printer-dialog");
  $("printer-button").addEventListener("click", openPrinters);
  $("printer-close").addEventListener("click", () => dialog.close());
  $("printer-search").addEventListener("input", renderPrinterList);
  closeOnBackdrop(dialog);
  closeOnBackdrop($("confirm-dialog"));
  const list = $("printer-list");
  list.addEventListener("change", (ev) => {
    if (ev.target.name === "printer") selectPrinter(ev.target.value);
  });
  // A tap chooses and closes. Arrow keys move the choice and leave the sheet
  // open (their click has no detail); Enter closes it.
  list.addEventListener("click", (ev) => {
    if (ev.detail > 0 && ev.target.closest(".pick")) dialog.close();
  });
  list.addEventListener("keydown", (ev) => {
    if (ev.key === "Enter" && ev.target.name === "printer") {
      ev.preventDefault();
      dialog.close();
    }
  });

  // which print
  const tabs = [$("tab-history"), $("tab-files")];
  $("tab-history").addEventListener("click", () => showPanel("history"));
  $("tab-files").addEventListener("click", () => showPanel("files"));
  for (const tab of tabs) {
    tab.addEventListener("keydown", (ev) => {
      if (ev.key !== "ArrowLeft" && ev.key !== "ArrowRight") return;
      ev.preventDefault();
      const other = tab === tabs[0] ? tabs[1] : tabs[0];
      other.focus();
      other.click();
    });
  }
  $("tab-files").tabIndex = -1;

  $("prints").addEventListener("change", (ev) => {
    if (ev.target.name !== "print") return;
    const job = state.prints.list[Number(ev.target.value)];
    if (job) pick(job.filename, job);
  });
  $("files").addEventListener("change", (ev) => {
    if (ev.target.name === "file") pick(ev.target.value, null);
  });
  const search = debounce(() => loadHistory(), 300);
  $("print-search").addEventListener("input", search);
  $("file-search").addEventListener("input", renderFiles);
  // Enter in a search box must search, not start a diagnosis.
  for (const box of [$("print-search"), $("file-search")]) {
    box.addEventListener("keydown", (ev) => {
      if (ev.key !== "Enter") return;
      ev.preventDefault();
      box.blur();
    });
  }
  $("more").addEventListener("click", () => loadHistory({ append: true }));
  $("refresh").addEventListener("click", () => {
    loadFiles();
    loadHistory();
    refreshHealth();
  });

  // photos
  for (const input of [$("camera"), $("picker")]) {
    input.addEventListener("change", () => {
      addPhotos(input.files);
      input.value = "";
    });
  }
  const drop = $("drop");
  for (const type of ["dragenter", "dragover"]) {
    drop.addEventListener(type, (ev) => {
      ev.preventDefault();
      drop.classList.add("over");
    });
  }
  for (const type of ["dragleave", "drop"]) {
    drop.addEventListener(type, (ev) => {
      ev.preventDefault();
      drop.classList.remove("over");
      if (type === "drop" && ev.dataTransfer) addPhotos(ev.dataTransfer.files);
    });
  }
  // A photo dropped beside the box would otherwise replace the page with it.
  for (const type of ["dragover", "drop"]) {
    document.addEventListener(type, (ev) => {
      if (ev.dataTransfer && Array.from(ev.dataTransfer.types || []).includes("Files")) ev.preventDefault();
    });
  }
  document.addEventListener("paste", (ev) => {
    const files = Array.from((ev.clipboardData && ev.clipboardData.files) || []);
    if (files.length && state.route.view === "compose") addPhotos(files);
  });

  // what you noticed: kept across a reload, which a phone does on its own
  $("notes").value = store.get("sessionStorage", KEY_NOTES) || "";
  $("notes").addEventListener("input", () => {
    state.draft += 1;
  });
  $("notes").addEventListener(
    "input",
    debounce(() => store.set("sessionStorage", KEY_NOTES, $("notes").value), 400)
  );
  $("compose").addEventListener("change", (ev) => {
    if (ev.target.name === "spool") state.draft += 1;
  });

  $("run-retry").addEventListener("click", () => {
    if (state.lastRequest) submit(state.lastRequest.request, state.lastRequest.draft);
    else go("#/");
  });
}

function wireSettings() {
  const form = $("settings-form");
  form.addEventListener("submit", (ev) => {
    ev.preventDefault();
    saveSettings();
  });
  form.addEventListener("input", () => {
    if (state.settings.loaded) markDirty(true);
  });
  $("s-cancel").addEventListener("click", loadSettings);
  $("s-reset").addEventListener("click", resetSettings);
  $("s-test-llm").addEventListener("click", testModel);
  $("s-base").addEventListener("input", renderEndpoint);
  $("s-base").addEventListener("change", () => {
    $("s-base").value = tidyBaseUrl($("s-base").value);
    renderEndpoint();
  });
  $("s-key").addEventListener("input", () => {
    state.settings.keyAction = "keep";
    renderKeyState();
  });
  $("s-key-clear").addEventListener("click", () => {
    $("s-key").value = "";
    state.settings.keyAction = "clear";
    renderKeyState();
    markDirty(true);
  });

  const host = $("s-printers");
  $("s-add-printer").addEventListener("click", () => {
    const row = printerRow({ name: "", url: "", nozzle_mm: 0.4, layer_height_mm: 0.2 }, true);
    host.append(row);
    renderNoPrinters();
    markDirty(true);
    row.querySelector(".p-name").focus();
  });
  $("s-add-filament").addEventListener("click", () => {
    const row = filamentRow({});
    $("s-filaments").append(row);
    renderNoFilaments();
    markDirty(true);
    row.querySelector(".f-name").focus();
  });
  $("s-filaments").addEventListener("click", (ev) => {
    if (!ev.target.closest(".f-del")) return;
    ev.target.closest(".filament").remove();
    renderNoFilaments();
    markDirty(true);
    settingsMsg("Removed. Save to make it so, or discard to bring it back.");
    $("s-add-filament").focus();
  });
  host.addEventListener("input", (ev) => {
    const row = ev.target.closest(".printer");
    if (row) syncPrinterRow(row);
  });
  host.addEventListener("change", (ev) => {
    const row = ev.target.closest(".printer");
    if (!row) return;
    if (ev.target.classList.contains("p-name")) ev.target.value = slug(ev.target.value);
    if (ev.target.classList.contains("p-url")) ev.target.value = tidyPrinterUrl(ev.target.value);
    syncPrinterRow(row);
  });
  host.addEventListener("click", (ev) => {
    const row = ev.target.closest(".printer");
    if (!row) return;
    if (ev.target.closest(".p-test")) {
      testPrinter(row);
    } else if (ev.target.closest(".p-del")) {
      // The focus was on the button that went with the row.
      const next = row.nextElementSibling && row.nextElementSibling.querySelector("summary");
      row.remove();
      renderNoPrinters();
      markDirty(true);
      settingsMsg("Removed. Save to make it so, or discard to bring it back.");
      (next || $("s-add-printer")).focus();
    } else if (ev.target.closest(".p-curve-clear")) {
      row.dataset.curveClear = "yes";
      row.querySelector(".p-curve-text").textContent = "The curve is removed when you save.";
      row.querySelector(".p-curve-clear").hidden = true;
      markDirty(true);
      row.querySelector(".p-ceiling").focus();
    } else if (ev.target.closest(".p-key-clear")) {
      row.querySelector(".p-key").value = "";
      row.dataset.keyClear = "yes";
      syncPrinterRow(row);
      markDirty(true);
    }
  });

  window.addEventListener("beforeunload", (ev) => {
    if (state.settings.dirty) ev.preventDefault();
  });
}

function wire() {
  window.addEventListener("hashchange", () => show(parseRoute(), false));
  // "#main" is not a route: followed as a link it would open the form.
  document.querySelector(".skip").addEventListener("click", (ev) => {
    ev.preventDefault();
    $("main").focus();
  });
  wireCompose();
  wireReports();
  wireSettings();
  document.addEventListener("visibilitychange", () => {
    if (document.visibilityState !== "visible" || !state.cfg) return;
    const route = state.route;
    if (route.view === "run" && route.id !== "direct" && $("run-error").hidden) {
      // Back from a locked screen: ask now, not when a timer that slept fires.
      clearTimeout(state.run.timer);
      poll(route.id, state.run.token);
    } else if (route.view === "compose") {
      refreshHealth();
      const P = state.prints;
      const stale = P.at && Date.now() - P.at > 60000;
      if (stale && !P.loading && !P.query && P.list.length <= PAGE) loadHistory();
    }
  });
}

wire();
syncCompose();
connect();
