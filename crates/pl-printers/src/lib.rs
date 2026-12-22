//! Moonraker over HTTP, for however many printers the config names.
//!
//! [`pl_moonraker`] already knows how to *build* a request — the method, the
//! params, the REST path, how to read the reply envelope. This crate is the
//! other half: the one transport that actually speaks, plus the four reads the
//! web service needs and nothing else.
//!
//! Deliberately read-mostly. Listing files, downloading a G-code, and querying
//! live objects cannot break anything; the two writes (`run_script`,
//! `start_print`) are reachable only through a printer that opted in with
//! `allow_print_start`, because "the website can start my printer" is a
//! different risk class from "the website can read my printer".
//!
//! [`pl_moonraker`]: pl_moonraker::Request

use pl_config::Printer;
use pl_moonraker::Request;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

/// Anything that went wrong between here and a printer.
#[derive(Debug, Error)]
pub enum Error {
    /// No connection, no reply. The common case, so it earns its own variant:
    /// the UI shows "not reachable", not a stack of socket strings.
    #[error("printer {printer} is not reachable at {url}: {reason}")]
    Offline {
        /// Config name of the printer that failed.
        printer: String,
        /// URL tried.
        url: String,
        /// Transport detail.
        reason: String,
    },
    /// It answered, with a non-2xx status.
    #[error("printer {printer} returned {status} for {path}: {body}")]
    Status {
        /// Config name.
        printer: String,
        /// HTTP status.
        status: u16,
        /// Request path.
        path: String,
        /// First bytes of the body, trimmed.
        body: String,
    },
    /// Moonraker's JSON-RPC `error` member.
    #[error("printer {printer}: rpc error {code}: {message}")]
    Rpc {
        /// Config name.
        printer: String,
        /// JSON-RPC code.
        code: i64,
        /// Message from Moonraker.
        message: String,
    },
    /// A 2xx reply that is not the shape the endpoint promises.
    #[error("printer {printer}: expected {expected} in the reply to {path}")]
    Shape {
        /// Config name.
        printer: String,
        /// What was looked for.
        expected: &'static str,
        /// Path asked.
        path: String,
    },
    /// A reply over the configured byte cap.
    #[error("printer {printer}: {path} is larger than the {max} byte limit")]
    TooLarge {
        /// Config name.
        printer: String,
        /// Path refused.
        path: String,
        /// The cap.
        max: usize,
    },
    /// TLS, DNS, or a URL the HTTP stack rejected.
    #[error("printer {printer}: {source}")]
    Http {
        /// Config name.
        printer: String,
        /// The HTTP stack's own error.
        #[source]
        source: reqwest::Error,
    },
    /// The typed request could not be carried by this transport at all.
    #[error("printer {printer}: {reason}")]
    Transport {
        /// Config name.
        printer: String,
        /// What could not be sent, and why.
        reason: String,
    },
}

/// The three verbs a Moonraker client needs. Everything else in this crate is
/// derived, so a test double implements three methods and nothing more.
pub trait Moonraker: Clone + Send + Sync + 'static {
    /// POST a JSON body and return the parsed envelope.
    fn post_json(
        &self,
        printer: &Printer,
        path: &str,
        body: &Value,
    ) -> impl std::future::Future<Output = Result<Value, Error>> + Send;

    /// GET a path and return the parsed envelope.
    fn get_json(
        &self,
        printer: &Printer,
        path: &str,
    ) -> impl std::future::Future<Output = Result<Value, Error>> + Send;

    /// GET a path as bytes, refusing anything over `max` — checked against
    /// `Content-Length` first, then against the streamed total, because a server
    /// that omits the header is still allowed to be a 4 GB file.
    fn get_bytes(
        &self,
        printer: &Printer,
        path: &str,
        max: usize,
    ) -> impl std::future::Future<Output = Result<Vec<u8>, Error>> + Send;
}

/// The real client: one `reqwest::Client`, shared, connection-pooled across
/// printers.
#[derive(Clone)]
pub struct Http {
    client: reqwest::Client,
}

impl Http {
    /// Build with a per-request timeout. Timeouts are not optional: a printer on
    /// a dead Wi-Fi node hangs the TCP socket, not the request.
    #[must_use]
    pub fn new(timeout: std::time::Duration) -> Self {
        Self {
            client: reqwest::Client::builder()
                .timeout(timeout)
                .connect_timeout(std::time::Duration::from_secs(5))
                .build()
                .unwrap_or_default(),
        }
    }

    /// Share an existing client instead of building one per transport.
    #[must_use]
    pub fn with_client(client: reqwest::Client) -> Self {
        Self { client }
    }
}

impl Moonraker for Http {
    async fn post_json(&self, printer: &Printer, path: &str, body: &Value) -> Result<Value, Error> {
        let url = format!("{}{path}", printer.base_url());
        let mut req = self.client.post(&url).json(body);
        if let Some(key) = &printer.api_key {
            req = req.header("X-Api-Key", key);
        }
        send_json(req, printer, path, &url).await
    }

    async fn get_json(&self, printer: &Printer, path: &str) -> Result<Value, Error> {
        let url = format!("{}{path}", printer.base_url());
        let mut req = self.client.get(&url);
        if let Some(key) = &printer.api_key {
            req = req.header("X-Api-Key", key);
        }
        send_json(req, printer, path, &url).await
    }

    async fn get_bytes(&self, printer: &Printer, path: &str, max: usize) -> Result<Vec<u8>, Error> {
        use futures_util::TryStreamExt;
        let url = format!("{}{path}", printer.base_url());
        let mut req = self.client.get(&url);
        if let Some(key) = &printer.api_key {
            req = req.header("X-Api-Key", key);
        }
        let resp = req.send().await.map_err(|e| Error::Offline {
            printer: printer.name.clone(),
            url: url.clone(),
            reason: e.to_string(),
        })?;
        let status = resp.status();
        if !status.is_success() {
            let body = resp.text().await.unwrap_or_default();
            return Err(Error::Status {
                printer: printer.name.clone(),
                status: status.as_u16(),
                path: path.to_string(),
                body: trim(&body),
            });
        }
        if resp.content_length().is_some_and(|len| len as usize > max) {
            return Err(Error::TooLarge {
                printer: printer.name.clone(),
                path: path.to_string(),
                max,
            });
        }
        let mut buf: Vec<u8> = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.try_next().await.map_err(|e| Error::Http {
            printer: printer.name.clone(),
            source: e,
        })? {
            if buf.len() + chunk.len() > max {
                return Err(Error::TooLarge {
                    printer: printer.name.clone(),
                    path: path.to_string(),
                    max,
                });
            }
            buf.extend_from_slice(&chunk);
        }
        Ok(buf)
    }
}

/// Send and decode, mapping transport failure to [`Error::Offline`] so the UI can
/// tell "the printer is down" apart from "the printer is angry".
async fn send_json(
    req: reqwest::RequestBuilder,
    printer: &Printer,
    path: &str,
    url: &str,
) -> Result<Value, Error> {
    let resp = req.send().await.map_err(|e| Error::Offline {
        printer: printer.name.clone(),
        url: url.to_string(),
        reason: e.to_string(),
    })?;
    let status = resp.status();
    let body = resp.text().await.map_err(|e| Error::Http {
        printer: printer.name.clone(),
        source: e,
    })?;
    if !status.is_success() {
        return Err(Error::Status {
            printer: printer.name.clone(),
            status: status.as_u16(),
            path: path.to_string(),
            body: trim(&body),
        });
    }
    let value: Value = serde_json::from_str(&body).map_err(|_| Error::Shape {
        printer: printer.name.clone(),
        expected: "a JSON envelope",
        path: path.to_string(),
    })?;
    // Moonraker reports RPC failures inside a 200 body, so the envelope has to
    // be checked even when the status said fine. A null `error` means no error —
    // forks include the key on success, and treating presence as failure makes a
    // healthy printer unreadable.
    if let Some(err) = value.get("error").filter(|e| !e.is_null()) {
        return Err(Error::Rpc {
            printer: printer.name.clone(),
            code: err.get("code").and_then(Value::as_i64).unwrap_or(-1),
            message: err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string(),
        });
    }
    Ok(value)
}

/// Send a typed [`Request`] and hand back its `result`.
pub async fn call<M: Moonraker>(m: &M, printer: &Printer, req: &Request) -> Result<Value, Error> {
    let path = req.rest_path();
    let body = req.params();
    let envelope = m.post_json(printer, path, &body).await?;
    Request::parse_response(&envelope).map_err(|e| match e {
        pl_moonraker::Error::Rpc { code, message } => Error::Rpc {
            printer: printer.name.clone(),
            code,
            message,
        },
        pl_moonraker::Error::Shape(want) => Error::Shape {
            printer: printer.name.clone(),
            expected: want,
            path: path.to_string(),
        },
        pl_moonraker::Error::Transport(reason) => Error::Transport {
            printer: printer.name.clone(),
            reason,
        },
    })
}

/// Is this printer there, and is Klipper actually ready?
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Health {
    /// Config name.
    pub name: String,
    /// Display label.
    pub label: String,
    /// Moonraker answered.
    pub moonraker: bool,
    /// Klipper's own state: `ready`, `startup`, `shutdown`, `error`.
    pub klippy_state: String,
    /// Components Moonraker failed to load, when any.
    pub failed_components: Vec<String>,
    /// Klipper's own words when it is not ready, from `/printer/info`.
    pub state_message: Option<String>,
    /// Human-readable problem, `None` when healthy.
    pub problem: Option<String>,
}

impl Health {
    /// Ready to talk to and print with.
    ///
    /// `failed_components` is checked even when `problem` is empty: Moonraker
    /// reports `klippy_state: ready` with the camera or a sensor dead, and a
    /// diagnosis that silently skips a failed sensor is worse than a red dot.
    #[must_use]
    pub fn ok(&self) -> bool {
        self.moonraker
            && self.klippy_state == "ready"
            && self.problem.is_none()
            && self.failed_components.is_empty()
    }
}

/// One probe's worth of printer state, for the sidebar and the diagnose footer.
///
/// `/server/info` is where `klippy_state` and `failed_components` live, on
/// Moonraker and on its forks. `/printer/info` is a *different* shape — it
/// reports `state`, not `klippy_state` — and asking one for the other's field
/// name is how a perfectly healthy printer gets reported as "klipper is
/// unknown". The second endpoint is only fetched when something is wrong, since
/// its `state_message` is the reason, and the reason is the useful part.
pub async fn health<M: Moonraker>(m: &M, printer: &Printer) -> Health {
    let base = Health {
        name: printer.name.clone(),
        label: printer.display().to_string(),
        moonraker: false,
        klippy_state: "unknown".into(),
        failed_components: Vec::new(),
        state_message: None,
        problem: None,
    };
    match m.get_json(printer, "/server/info").await {
        Ok(v) => {
            let result = v.get("result").cloned().unwrap_or(Value::Null);
            let state = result
                .get("klippy_state")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
            // Absent means old enough not to report it, which is not "disconnected".
            let connected = result
                .get("klippy_connected")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let failed: Vec<String> = result
                .get("failed_components")
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mut problem = match (connected, state.as_str()) {
                (false, _) => Some("moonraker is up but klipper is not connected".to_string()),
                (true, "ready") if failed.is_empty() => None,
                (true, "ready") => Some(format!(
                    "{} component(s) failed: {}",
                    failed.len(),
                    failed.join(", ")
                )),
                (_, other) => Some(format!("klipper is {other}")),
            };
            let mut state_message = None;
            if problem.is_some() {
                if let Ok(info) = m.get_json(printer, "/printer/info").await {
                    if let Some(msg) = info
                        .get("result")
                        .and_then(|r| r.get("state_message"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        state_message = Some(msg.to_string());
                        problem = Some(format!("{} — {}", problem.unwrap_or_default(), msg));
                    }
                }
            }
            Health {
                moonraker: true,
                klippy_state: state,
                failed_components: failed,
                state_message,
                problem,
                ..base
            }
        }
        Err(e) => Health {
            problem: Some(e.to_string()),
            ..base
        },
    }
}

/// A G-code file as Moonraker's file list shows it. Every field is optional at
/// the wire level — Mainsail, Fluidd and older Moonrakers disagree — hence the
/// defaults, so one missing `slicer_version` does not fail the whole listing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GcodeFile {
    /// Path relative to `gcodes/`, e.g. `tests/line_width_strip.gcode`.
    ///
    /// `path` is the same field under Kalico, whose file listing renamed it.
    #[serde(alias = "path")]
    pub filename: String,
    /// Unix seconds of last modification.
    #[serde(default)]
    pub modified: f64,
    /// Bytes.
    #[serde(default)]
    pub size: u64,
    /// Slicer that emitted the header.
    #[serde(default)]
    pub slicer: Option<String>,
    /// Slicer version string.
    #[serde(default)]
    pub slicer_version: Option<String>,
    /// Slicer's own estimate, seconds.
    #[serde(default)]
    pub estimated_time: f64,
    /// Filament used, mm.
    #[serde(default)]
    pub filament_total: f64,
    /// Nominal layer height, mm.
    #[serde(default)]
    pub layer_height: f64,
    /// First-layer height, mm.
    #[serde(default)]
    pub first_layer_height: f64,
    /// Part height, mm.
    #[serde(default)]
    pub object_height: f64,
    /// Nozzle diameters the file was sliced for. The file list sends an array;
    /// job metadata and `/server/files/metadata` send a bare number.
    #[serde(default, deserialize_with = "de_one_or_many")]
    pub nozzle_diameter: Vec<f64>,
}

/// Accept `0.4` or `[0.4, 0.6]` for the same field, because forks disagree.
fn de_one_or_many<'de, D>(d: D) -> Result<Vec<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Shape {
        One(f64),
        Many(Vec<f64>),
        Other,
    }
    Ok(match Shape::deserialize(d) {
        Ok(Shape::One(v)) => vec![v],
        Ok(Shape::Many(v)) => v,
        _ => Vec::new(),
    })
}

impl GcodeFile {
    /// Whether printlab should offer this file.
    #[must_use]
    pub fn is_gcode(&self) -> bool {
        matches!(
            self.filename.rsplit('.').next().unwrap_or_default(),
            "gcode" | "gco" | "g"
        )
    }

    /// Size in MiB, for the picker.
    #[must_use]
    pub fn size_mib(&self) -> f64 {
        self.size as f64 / (1024.0 * 1024.0)
    }
}

/// Directories to descend into, and how many files to return. Without a cap a
/// printer used as a general archive returns 4 000 entries and the picker is
/// unusable; the newest `MAX_FILES` is what anyone actually wants.
pub const MAX_DEPTH: usize = 3;
/// Most files returned from one listing.
pub const MAX_FILES: usize = 300;

/// Every G-code under the printer's `gcodes_root`, shallowest-first, newest
/// first. Directory failures are swallowed: a subdir with a permissions problem
/// must not hide the files that are readable.
pub async fn list_gcodes<M: Moonraker>(m: &M, printer: &Printer) -> Vec<GcodeFile> {
    let mut out: Vec<GcodeFile> = Vec::new();
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    // A breadth-first worklist rather than recursion: an `async fn` that awaits
    // itself has no finite layout, and a queue also gives one obvious place to
    // stop. A printer used as a photo archive has thousands of directories.
    let mut queue: std::collections::VecDeque<(String, usize)> = std::collections::VecDeque::new();
    queue.push_back((String::new(), 0usize));
    let mut listed_dirs = 0usize;
    while let Some((dir, depth)) = queue.pop_front() {
        if depth > MAX_DEPTH || out.len() >= MAX_FILES {
            continue;
        }
        let (files, dirs) = list_dir(m, printer, &dir).await;
        for mut f in files {
            if out.len() >= MAX_FILES {
                break;
            }
            // A nested listing gives names relative to its own directory, and a
            // download needs the path from `gcodes/`. The flat form already
            // includes the prefix, so only add what is missing.
            if !dir.is_empty() && !f.filename.starts_with(&format!("{dir}/")) {
                f.filename = format!("{dir}/{}", f.filename);
            }
            // The flat fallback can repeat a file the directory endpoint already
            // gave, and a duplicate in a picker reads like two prints.
            if seen.insert(f.filename.clone()) {
                out.push(f);
            }
        }
        for name in dirs {
            if listed_dirs >= 40 {
                break;
            }
            listed_dirs += 1;
            queue.push_back((
                if dir.is_empty() {
                    name
                } else {
                    format!("{dir}/{name}")
                },
                depth + 1,
            ));
        }
    }
    out.retain(GcodeFile::is_gcode);
    out.sort_by(|a, b| {
        b.modified
            .partial_cmp(&a.modified)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    out.truncate(MAX_FILES);
    out
}

/// One directory, from whichever endpoint this server actually serves.
///
/// Three shapes are in the wild and they disagree about more than the URL:
/// `server.files.directory` (Moonraker ≥ 0.8 and Kalico) nests `files` and `dirs`
/// under `result`; the legacy `/server/files/gcodes` returns a bare array and is
/// gone entirely on Kalico; `/server/files/list` also returns an array but calls
/// the field `path`. Trying them in order costs an old server one extra request,
/// costs a new one none, and beats maintaining a version matrix.
async fn list_dir<M: Moonraker>(
    m: &M,
    printer: &Printer,
    dir: &str,
) -> (Vec<GcodeFile>, Vec<String>) {
    let root = printer.gcodes_root.trim_matches('/');
    let rel = match (root.is_empty(), dir.is_empty()) {
        (true, _) => dir.to_string(),
        (false, true) => root.to_string(),
        (false, false) => format!("{root}/{dir}"),
    };
    let encoded = encode_path(&rel);
    let mut paths = vec![format!("/server/files/directory?root=gcodes&dir={encoded}")];
    if rel.is_empty() {
        paths.push("/server/files/gcodes".into());
        paths.push("/server/files/list?root=gcodes".into());
    } else {
        paths.push(format!("/server/files/gcodes/{encoded}"));
        paths.push(format!("/server/files/list?root=gcodes&sub_path={encoded}"));
    }
    for path in paths {
        let Ok(envelope) = m.get_json(printer, &path).await else {
            continue;
        };
        let Some(result) = envelope.get("result") else {
            continue;
        };
        // Bare array: the legacy root listing, and Kalico's flat one.
        if let Some(arr) = result.as_array() {
            let files = arr
                .iter()
                .filter_map(|f| serde_json::from_value::<GcodeFile>(f.clone()).ok())
                .filter(GcodeFile::is_gcode)
                .collect::<Vec<_>>();
            if !files.is_empty() {
                return (files, Vec::new());
            }
            continue;
        }
        let files = result
            .get("files")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    // Some versions list directories among the files, and a
                    // directory has no size to analyze.
                    .filter(|f| f.get("type").and_then(Value::as_str) != Some("dir"))
                    .filter_map(|f| serde_json::from_value::<GcodeFile>(f.clone()).ok())
                    .filter(GcodeFile::is_gcode)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let dirs = result
            .get("dirs")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|d| d.get("dirname").and_then(Value::as_str))
                    // `.thumbs` is a directory of PNGs, not a place with prints.
                    .filter(|d| !d.starts_with('.'))
                    .map(str::to_string)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        if !files.is_empty() || !dirs.is_empty() {
            return (files, dirs);
        }
    }
    (Vec::new(), Vec::new())
}

/// Download a file's text, capped. Returns the program, not its features —
/// turning it into numbers is [`pl_gcode`]'s job, and it happens in
/// `pl_diagnose`.
pub async fn download_gcode<M: Moonraker>(
    m: &M,
    printer: &Printer,
    filename: &str,
    max_bytes: usize,
) -> Result<String, Error> {
    let path = format!("/server/files/gcodes/{}", encode_path(filename));
    let bytes = m.get_bytes(printer, &path, max_bytes).await?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// The objects worth reading before asking a model anything, in one round trip:
/// live temperatures, the toolhead's real limits, and `configfile` — which is
/// the printer's actual `[extruder] pressure_advance`, `[printer] max_accel` and
/// nozzle diameter rather than what the slicer assumed.
pub const QUERY_OBJECTS: &[&str] = &[
    "toolhead",
    "extruder",
    "heater_bed",
    "fan",
    "gcode_move",
    "configfile",
    "print_stats",
    "idle_timeout",
    "virtual_sdcard",
    "system_stats",
];

/// Live state plus configuration, as a compact object for the prompt.
pub async fn live_state<M: Moonraker>(m: &M, printer: &Printer) -> Result<Value, Error> {
    let req = Request::Query {
        objects: QUERY_OBJECTS.iter().map(|s| (*s).to_string()).collect(),
    };
    let result = call(m, printer, &req).await?;
    let status = result.get("status").cloned().ok_or_else(|| Error::Shape {
        printer: printer.name.clone(),
        expected: "status",
        path: req.rest_path().to_string(),
    })?;
    Ok(condense(&status))
}

/// Reduce Moonraker's reply to what a diagnosis can use.
///
/// The raw reply is tens of kilobytes (`configfile.settings` carries every
/// section, and `system_stats` every core's history) and most of it is noise the
/// model will pattern-match on instead of thinking about. What survives: the
/// thermal truth, the kinematic limits, the config keys that explain a defect,
/// and the identity of the machine.
#[must_use]
pub fn condense(status: &Value) -> Value {
    let pick = |obj: &str, keys: &[&str]| -> Value {
        let mut out = serde_json::Map::new();
        if let Some(src) = status.get(obj) {
            for k in keys {
                if let Some(v) = src.get(k) {
                    out.insert((*k).to_string(), round_numbers(v));
                }
            }
        }
        Value::Object(out)
    };
    let mut out = serde_json::Map::new();
    out.insert(
        "extruder".into(),
        pick(
            "extruder",
            &["temperature", "target", "power", "can_extrude"],
        ),
    );
    out.insert(
        "heater_bed".into(),
        pick("heater_bed", &["temperature", "target", "power"]),
    );
    out.insert("fan".into(), pick("fan", &["speed", "rpm"]));
    out.insert(
        "toolhead".into(),
        pick(
            "toolhead",
            &[
                "max_velocity",
                "max_accel",
                "square_corner_velocity",
                "position",
                "homed_axes",
            ],
        ),
    );
    out.insert(
        "print_stats".into(),
        pick(
            "print_stats",
            &[
                "state",
                "message",
                "filename",
                "print_duration",
                "total_duration",
            ],
        ),
    );
    out.insert(
        "idle_timeout".into(),
        pick("idle_timeout", &["state", "printing_time"]),
    );

    // Config: only the sections whose values a photo can be evidence about.
    if let Some(settings) = status.get("configfile").and_then(|c| c.get("settings")) {
        let mut cfg = serde_json::Map::new();
        for (section, keys) in CONFIG_SECTIONS {
            let Some(sec) = settings.get(*section) else {
                continue;
            };
            let mut m = serde_json::Map::new();
            for k in keys.iter() {
                if let Some(v) = sec.get(*k) {
                    m.insert((*k).to_string(), round_numbers(v));
                }
            }
            if !m.is_empty() {
                cfg.insert((*section).to_string(), Value::Object(m));
            }
        }
        for section in CONFIG_PRESENT {
            let hit = settings
                .as_object()
                .into_iter()
                .flat_map(|o| o.keys())
                .find(|k| k.starts_with(section));
            if let Some(name) = hit {
                cfg.insert(name.clone(), json!(true));
            }
        }
        out.insert("config".into(), Value::Object(cfg));
    }
    Value::Object(out)
}

/// Round floats so the prompt does not carry `0.040000000000000001`.
fn round_numbers(v: &Value) -> Value {
    match v {
        Value::Number(n) => match n.as_f64() {
            Some(f) if f.is_finite() => serde_json::Number::from_f64((f * 1e5).round() / 1e5)
                .map(Value::Number)
                .unwrap_or_else(|| v.clone()),
            _ => v.clone(),
        },
        Value::Array(items) => Value::Array(items.iter().map(round_numbers).collect()),
        other => other.clone(),
    }
}

/// Config sections worth quoting to a model, and the keys within them. A section
/// listed with no keys is reported as present-or-absent only: that the printer
/// *has* a filament sensor is evidence; its pin is not.
const CONFIG_SECTIONS: &[(&str, &[&str])] = &[
    (
        "printer",
        &[
            "max_velocity",
            "max_accel",
            "minimum_cruise_ratio",
            "square_corner_velocity",
            "kinematics",
        ],
    ),
    (
        "extruder",
        &[
            "nozzle_diameter",
            "filament_diameter",
            "pressure_advance",
            "pressure_advance_smooth_time",
            "max_extrude_cross_section",
            "max_extrude_only_distance",
            "max_extrude_velocity",
            "retract_speed",
            "retract_length",
            "rotation_distance",
            "step_angle",
            "microsteps",
            "min_temp",
            "max_temp",
            "smooth_time",
            "instantaneous_corner_velocity",
        ],
    ),
    ("heater_bed", &["min_temp", "max_temp"]),
    ("fan", &["max_power", "kick_start_time", "off_below"]),
    (
        "input_shaper",
        &[
            "shaper_type_x",
            "shaper_type_y",
            "shaper_freq_x",
            "shaper_freq_y",
            "damping_ratio_x",
            "damping_ratio_y",
        ],
    ),
    ("probe", &["z_offset", "speed", "lift_speed", "samples"]),
];

/// Sections reported as a bare presence flag.
const CONFIG_PRESENT: &[&str] = &[
    "filament_motion_sensor",
    "filament_switch_sensor",
    "force_move",
    "resonance_tester",
    "z_tilt",
    "bed_mesh",
    "idle_timeout",
];

/// Percent-encode a G-code path, keeping the separators.
///
/// Filenames on these machines are `benchy 3db - 0.2mm.gcode` and worse, so this
/// is the difference between "works" and "404 on half my files".
#[must_use]
pub fn encode_path(path: &str) -> String {
    let mut out = String::with_capacity(path.len());
    for b in path.as_bytes() {
        match b {
            b'/' | b'-' | b'_' | b'.' | b'~' => out.push(*b as char),
            b' ' => out.push_str("%20"),
            _ if b.is_ascii_alphanumeric() => out.push(*b as char),
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// One finished (or running, or dead) job from Moonraker's history.
///
/// This is what turns "which print are these photos from?" into a choice instead
/// of a filename the user has to remember. Only the history knows that a print
/// ran six hours, failed at 82%, and used 214 mm of filament — all of it
/// evidence, none of it visible in a photograph.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrintJob {
    /// Moonraker's job id.
    pub job_id: String,
    /// Path relative to `gcodes/`.
    pub filename: String,
    /// `completed`, `cancelled`, `error`, `in_progress`, `pending`.
    pub status: String,
    /// Whether the G-code still exists. False after a cleanup, in which case the
    /// context is still useful but the file cannot be analyzed.
    #[serde(default)]
    pub exists: bool,
    /// Unix seconds.
    #[serde(default)]
    pub start_time: f64,
    /// Unix seconds; 0 while still running.
    #[serde(default)]
    pub end_time: f64,
    /// Print-only duration, seconds.
    #[serde(default)]
    pub print_duration: f64,
    /// Including pauses and heat-up, seconds.
    #[serde(default)]
    pub total_duration: f64,
    /// Filament advanced, mm. The wire name is `filament_used` on every server
    /// in the field; a struct that invents its own name reads zero, and a report
    /// that says "used 0 mm" is worse than one that says nothing.
    #[serde(default, alias = "filament_used")]
    pub filament_mm: f64,
    /// Layer height from the file's metadata, mm.
    #[serde(default)]
    pub layer_height: f64,
    /// First-layer height, mm.
    #[serde(default)]
    pub first_layer_height: f64,
    /// Layer count, when the slicer wrote it.
    #[serde(default)]
    pub layer_count: f64,
    /// Part height, mm.
    #[serde(default)]
    pub object_height: f64,
    /// Klipper's failure text, when the status is `error`.
    #[serde(default)]
    pub message: Option<String>,
}

impl PrintJob {
    /// When it finished, or started: what a "most recent" list sorts on.
    #[must_use]
    pub fn when(&self) -> f64 {
        if self.end_time > 0.0 {
            self.end_time
        } else {
            self.start_time
        }
    }

    /// Whether the G-code behind this job can still be fetched and parsed.
    #[must_use]
    pub fn analysable(&self) -> bool {
        self.exists && self.filename.ends_with(".gcode")
    }
}

/// A page of job history.
#[derive(Debug, Clone, Serialize)]
pub struct HistoryPage {
    /// Jobs the printer has recorded, for "load more". `0` when the server only
    /// counts the page it sent (Kalico), which is why `has_more` exists.
    pub total: usize,
    /// How many this call skipped, echoed back as the client's cursor.
    pub offset: usize,
    /// Whether asking for another page is worth the round trip.
    pub has_more: bool,
    /// Newest first.
    pub jobs: Vec<PrintJob>,
}

/// Most recent Moonraker error text in a history reply, if it carried one.
fn job_message(job: &Value) -> Option<String> {
    ["message", "error_message"]
        .iter()
        .find_map(|k| job.get(*k).and_then(Value::as_str))
        .map(str::to_string)
}

/// Recent print history, newest first.
///
/// Ordered by `start_time`, not `status`, because the question is "what did I
/// print last".
///
/// Moonraker answers `/server/history/jobs` and paginates with `offset`; Kalico
/// (a fork with the same plugin) 404s that path, answers `/server/history/list`,
/// paginates with `start`, and ignores `offset` — so a naive port silently shows
/// the same five jobs forever. Both are tried, and `has_more` is computed from
/// what the server actually reported rather than assumed.
pub async fn history<M: Moonraker>(
    m: &M,
    printer: &Printer,
    limit: usize,
    offset: usize,
) -> Result<HistoryPage, Error> {
    let limit = limit.clamp(1, 50);
    let attempts = [
        format!(
            "/server/history/jobs?limit={limit}&offset={offset}&order_by=start_time&order_dir=desc"
        ),
        format!("/server/history/list?limit={limit}&start={offset}"),
    ];
    let mut last: Option<Error> = None;
    for path in attempts {
        match m.get_json(printer, &path).await {
            Ok(envelope) => return Ok(parse_history(envelope, limit, offset)),
            // Keep the *first* failure: it is `/server/history/jobs`, the
            // documented one, and "that printer has no history endpoint" is more
            // usefully said about the URL in the docs than about a fallback.
            Err(e) => {
                if last.is_none() {
                    last = Some(e);
                }
            }
        }
    }
    // Neither answered: the caller gets the first failure, which is the endpoint
    // the docs name, and the UI says "no history available" and offers files.
    Err(last.unwrap_or_else(|| Error::Rpc {
        printer: printer.name.clone(),
        code: -32000,
        message: "no history endpoint answered".into(),
    }))
}

/// Both history shapes: `{"jobs":…, "count":…}` at the top level, or the same
/// under `result`.
fn parse_history(envelope: Value, limit: usize, offset: usize) -> HistoryPage {
    let src = envelope
        .get("result")
        .filter(|r| r.get("jobs").is_some())
        .unwrap_or(&envelope);
    let jobs: Vec<PrintJob> = src
        .get("jobs")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(|j| {
                    let mut job = serde_json::from_value::<PrintJob>(j.clone()).ok()?;
                    // The interesting numbers live under `metadata` and are only
                    // present for files the slicer labelled.
                    if let Some(md) = j.get("metadata") {
                        let read = |dst: &mut f64, key: &str| {
                            if *dst == 0.0 {
                                if let Some(v) = md.get(key).and_then(Value::as_f64) {
                                    *dst = v;
                                }
                            }
                        };
                        read(&mut job.layer_height, "layer_height");
                        read(&mut job.first_layer_height, "first_layer_height");
                        read(&mut job.object_height, "object_height");
                        read(&mut job.layer_count, "layer_count");
                    }
                    job.message = job_message(j);
                    Some(job)
                })
                .collect()
        })
        .unwrap_or_default();
    // Moonraker's `count` is the size of the archive; Kalico's is the size of
    // the page. A count no larger than what was handed over proves nothing, so
    // it is dropped rather than shown as "5 of 5 recorded".
    let total = src
        .get("count")
        .and_then(Value::as_u64)
        .map(|c| c as usize)
        .filter(|c| *c > jobs.len());
    let has_more =
        total.is_some_and(|t| offset + jobs.len() < t) || (total.is_none() && jobs.len() == limit);
    HistoryPage {
        total: total.unwrap_or(0),
        offset,
        has_more,
        jobs,
    }
}

/// Recent jobs whose filename contains `needle`, case-insensitively.
///
/// Moonraker's history endpoint has no name filter, so this pages through the
/// most recent `max` jobs and filters here. The bound is the point: searching a
/// five-year archive for a substring nobody quite remembers is not worth 40
/// round trips.
pub async fn search_history<M: Moonraker>(
    m: &M,
    printer: &Printer,
    needle: &str,
    max: usize,
) -> Result<Found, Error> {
    let needle = needle.trim().to_lowercase();
    let mut out = Found::default();
    if needle.is_empty() {
        return Ok(out);
    }
    let mut offset = 0usize;
    while offset < max {
        let page = history(m, printer, 50, offset).await?;
        if page.jobs.is_empty() {
            break;
        }
        out.searched += page.jobs.len();
        out.jobs.extend(
            page.jobs
                .iter()
                .filter(|j| j.filename.to_lowercase().contains(&needle))
                .cloned(),
        );
        offset += 50;
        if !page.has_more {
            break;
        }
    }
    Ok(out)
}

/// What a history search found, and how far back it looked.
#[derive(Debug, Clone, Default)]
pub struct Found {
    /// The jobs whose file name matched, newest first.
    pub jobs: Vec<PrintJob>,
    /// How many records were read to find them: the history's length when
    /// that is less than the search's bound.
    pub searched: usize,
}

/// A printer that is not in the config yet, for settings' "test before you save".
#[must_use]
pub fn scratch_printer(url: &str, api_key: Option<String>) -> Printer {
    Printer {
        name: "probe".into(),
        label: Some("connection test".into()),
        url: pl_config::normalize_printer_url(url),
        api_key,
        api_key_env: None,
        gcodes_root: String::new(),
        nozzle_mm: 0.4,
        layer_height_mm: 0.2,
        filament_diameter_mm: 1.75,
        max_volumetric_speed_mm3_s: None,
        flow_ceiling_curve: Vec::new(),
        allow_print_start: false,
    }
}

/// Refuse a write unless the operator opted this printer in.
pub fn guard_write(printer: &Printer, what: &str) -> Result<(), Error> {
    if printer.allow_print_start {
        Ok(())
    } else {
        Err(Error::Rpc {
            printer: printer.name.clone(),
            code: -32001,
            message: format!(
                "{what} is disabled for this printer; set \"allow_print_start\": true to allow it"
            ),
        })
    }
}

/// Start a job already in `gcodes/`. Gated by [`guard_write`].
pub async fn start_print<M: Moonraker>(
    m: &M,
    printer: &Printer,
    filename: &str,
) -> Result<Value, Error> {
    guard_write(printer, "starting a print")?;
    call(
        m,
        printer,
        &Request::PrintStart {
            filename: filename.to_string(),
        },
    )
    .await
}

/// Run one G-code line. Gated too: a script can move the toolhead.
pub async fn run_script<M: Moonraker>(
    m: &M,
    printer: &Printer,
    script: &str,
) -> Result<Value, Error> {
    guard_write(printer, "running a script")?;
    call(
        m,
        printer,
        &Request::Gcode {
            script: script.to_string(),
        },
    )
    .await
}

/// Trim a body for an error message without cutting a UTF-8 char in half.
fn trim(body: &str) -> String {
    let flat: String = body.chars().take(400).collect();
    flat.trim().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn printer() -> Printer {
        Printer {
            name: "voron".into(),
            label: None,
            url: "http://192.168.1.50:7125".into(),
            api_key: Some("mk".into()),
            api_key_env: None,
            gcodes_root: String::new(),
            nozzle_mm: 0.4,
            layer_height_mm: 0.2,
            filament_diameter_mm: 1.75,
            max_volumetric_speed_mm3_s: Some(21.0),
            flow_ceiling_curve: vec![],
            allow_print_start: false,
        }
    }

    #[test]
    fn paths_survive_real_filenames() {
        assert_eq!(
            encode_path("benchy 3db - 0.2mm.gcode"),
            "benchy%203db%20-%200.2mm.gcode"
        );
        assert_eq!(encode_path("sub dir/a#1.gcode"), "sub%20dir/a%231.gcode");
        assert_eq!(
            encode_path("keep/this-1_2~3.gcode"),
            "keep/this-1_2~3.gcode"
        );
        assert_eq!(encode_path("emoji😀.gcode"), "emoji%F0%9F%98%80.gcode");
    }

    #[test]
    fn file_detection_ignores_what_a_camera_directory_holds() {
        let mut f = GcodeFile {
            filename: "x.gcode".into(),
            modified: 0.0,
            size: 1 << 20,
            slicer: None,
            slicer_version: None,
            estimated_time: 0.0,
            filament_total: 0.0,
            layer_height: 0.0,
            first_layer_height: 0.0,
            object_height: 0.0,
            nozzle_diameter: vec![],
        };
        assert!(f.is_gcode());
        f.filename = "timelapse.mp4".into();
        assert!(!f.is_gcode());
        f.filename = "old.gco".into();
        assert!(f.is_gcode());
        f.filename = "no_extension".into();
        assert!(!f.is_gcode());
        assert_eq!(GcodeFile { size: 5 << 20, ..f }.size_mib(), 5.0);
    }

    #[test]
    fn a_partial_moonraker_file_entry_still_deserializes() {
        let f: GcodeFile = serde_json::from_value(json!({
            "filename": "a/b.gcode", "size": 1234, "modified": 1700000000.0
        }))
        .expect("missing optional fields must not fail the listing");
        assert_eq!(f.filename, "a/b.gcode");
        assert!(f.slicer.is_none());
        assert!(f.is_gcode());
    }

    #[test]
    fn condensing_keeps_the_explaining_keys_and_drops_the_rest() {
        let status = json!({
            "extruder": {"temperature": 204.9999999999, "power": 0.123456789, "can_extrude": true,
                          "smooth_time": 0.75, "heater": {"power": 0.0}},
            "toolhead": {"max_velocity": 500.0, "max_accel": 12000.0, "position": [10.0, 2.0, 0.2, 0.0],
                          "kinematics": "corexy", "motion_queue": "a 40 KB string"},
            "configfile": {"settings": {
                "printer": {"max_accel": 12000, "minimum_cruise_ratio": 0.5, "kinematics": "corexy"},
                "extruder": {"nozzle_diameter": 0.4, "pressure_advance": 0.038, "max_extrude_only_distance": 500},
                "input_shaper": {"shaper_type_x": "mzf"},
                "force_move": {"enable_stepper_x": true},
                "bluetooth": {},
                "gcode_macro FOO": {"gcode": "...30 KB of macros..."}
            }},
            "system_stats": {"cpu_info": "very long", "sysread": {"mem": 12345}},
            "virtual_sdcard": {"file_path": "/home/pi/gcode/x.gcode", "progress": 0.5}
        });
        let c = condense(&status);
        assert_eq!(
            c["extruder"]["temperature"], 205.0,
            "rounded for the prompt"
        );
        assert_eq!(
            c["toolhead"]["position"],
            json!([10.0, 2.0, 0.2, 0.0]),
            "arrays survive"
        );
        assert_eq!(c["config"]["extruder"]["pressure_advance"], 0.038);
        assert_eq!(
            c["config"]["input_shaper"]["shaper_type_x"], "mzf",
            "the shaper in use explains ringing"
        );
        assert_eq!(
            c["config"]["force_move"],
            json!(true),
            "presence, not contents"
        );
        assert!(
            c["config"].get("gcode_macro FOO").is_none(),
            "macros are not evidence"
        );
        assert!(
            c.get("system_stats").is_none(),
            "cpu history is not evidence"
        );
        assert!(c["toolhead"].get("motion_queue").is_none());
        assert_eq!(c["toolhead"]["max_accel"], 12000.0);
        let text = c.to_string();
        assert!(
            text.len() < 2000,
            "condensed state must stay small: {} bytes",
            text.len()
        );
    }

    #[test]
    fn writes_are_refused_until_the_printer_opts_in() {
        let p = printer();
        let err = guard_write(&p, "starting a print").unwrap_err();
        assert!(err.to_string().contains("allow_print_start"), "{err}");
        let on = Printer {
            allow_print_start: true,
            ..p
        };
        guard_write(&on, "starting a print").expect("opted in");
    }

    #[test]
    fn rest_paths_come_from_the_typed_requests() {
        assert_eq!(Request::PrintPause.rest_path(), "/printer/print/pause");
        assert_eq!(
            Request::Tune {
                param: pl_moonraker::Tunable::Accel,
                value: 9000.0
            }
            .params()["script"],
            "SET_VELOCITY_LIMIT ACCEL=9000"
        );
    }

    #[test]
    fn health_reports_the_problem_not_just_the_status_code() {
        let base = Health {
            name: "v".into(),
            label: "v".into(),
            moonraker: true,
            klippy_state: "shutdown".into(),
            failed_components: vec![],
            state_message: Some("Move out of range".into()),
            problem: None,
        };
        assert!(!base.ok());
        let ready = Health {
            klippy_state: "ready".into(),
            problem: None,
            ..base.clone()
        };
        assert!(ready.ok());
        let degraded = Health {
            failed_components: vec!["camera".into()],
            ..ready
        };
        assert!(
            !degraded.ok(),
            "a failed component is a problem worth showing"
        );
    }

    #[test]
    fn history_entries_survive_partial_metadata() {
        let job: PrintJob = serde_json::from_value(json!({
            "job_id": "job_1", "filename": "a/b.gcode", "status": "error",
            "exists": true, "end_time": 0.0, "start_time": 10.0,
            "print_duration": 300.0, "filament_used": 214.0,
            "message": "Move out of range", "metadata": {"layer_height": 0.2}
        }))
        .expect("moonraker's own shape must parse");
        assert_eq!(job.status, "error");
        assert_eq!(job.when(), 10.0, "no end time falls back to start");
        assert_eq!(
            job.filament_mm, 214.0,
            "the wire name is filament_used; asserting it stayed zero here is how a\n             report that says 'used 0 mm' shipped for a whole release"
        );
        assert!(job.analysable());
        assert_eq!(
            job_message(&json!({"message": "Move out of range"})).as_deref(),
            Some("Move out of range")
        );
    }

    #[test]
    fn a_deleted_file_is_context_but_not_evidence() {
        let mut job: PrintJob = serde_json::from_value(json!({
            "job_id": "j", "filename": "gone.gcode", "status": "completed", "exists": false
        }))
        .unwrap();
        assert!(!job.analysable(), "no file to download");
        job.filename = "photo.jpg".into();
        assert!(!job.analysable(), "history can hold non-gcode entries");
        job.filename = "still.gcode".into();
        job.exists = true;
        assert!(job.analysable());
    }

    #[test]
    fn the_probe_printer_gets_a_sane_url() {
        let p = scratch_printer("192.168.1.77", Some("k".into()));
        assert_eq!(p.url, "http://192.168.1.77:7125");
        assert_eq!(p.name, "probe");
        assert!(!p.allow_print_start, "a probe must never be able to print");
        assert_eq!(scratch_printer("http://h:7126", None).url, "http://h:7126");
    }

    // The network half is exercised through the stub in pl-web's and
    // pl-diagnose's tests, where a whole request pipeline can be asserted on.

    // --- the wire, as forks actually answer it -------------------------------
    //
    // These fakes answer one path each and 404 every other path. That is the
    // whole point: every endpoint bug this crate has had — `klippy_state` read
    // from `/printer/info` (which has no such field), `/server/files/gcodes`
    // (gone on Kalico), `offset=` (ignored there) — passed a fake that answered
    // any path with the same forgiving body.

    #[derive(Clone)]
    struct Fork {
        routes: Vec<(String, Value)>,
        called: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Fork {
        fn new(routes: &[(&str, Value)]) -> Self {
            let mut routes: Vec<(String, Value)> = routes
                .iter()
                .map(|(p, b)| (p.to_string(), b.clone()))
                .collect();
            // Longest prefix wins, so a test can register `/server/files/directory`
            // and also the `?dir=tests` variant without the general one swallowing
            // the specific one — which is how a router behaves, and how this fake
            // has to or it lies about the recursion.
            routes.sort_by_key(|(p, _)| std::cmp::Reverse(p.len()));
            Self {
                routes,
                called: std::sync::Arc::new(std::sync::Mutex::new(Vec::new())),
            }
        }

        fn paths(&self) -> Vec<String> {
            self.called
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clone()
        }

        fn answer(&self, path: &str) -> Result<Value, Error> {
            self.called
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(path.to_string());
            self.routes
                .iter()
                .find(|(p, _)| path.starts_with(p.as_str()))
                .map(|(_, b)| b.clone())
                .ok_or_else(|| Error::Status {
                    printer: "voron".into(),
                    status: 404,
                    path: path.to_string(),
                    body: "Not Found".into(),
                })
        }
    }

    impl Moonraker for Fork {
        async fn get_json(&self, _p: &Printer, path: &str) -> Result<Value, Error> {
            self.answer(path)
        }

        async fn post_json(&self, _p: &Printer, path: &str, _body: &Value) -> Result<Value, Error> {
            self.answer(path)
        }

        async fn get_bytes(&self, _p: &Printer, path: &str, _max: usize) -> Result<Vec<u8>, Error> {
            Err(Error::Status {
                printer: "voron".into(),
                status: 404,
                path: path.to_string(),
                body: "Not Found".into(),
            })
        }
    }

    fn klippy(state: &str, connected: bool, failed: &[&str]) -> Value {
        json!({"result": {
            "klippy_connected": connected,
            "klippy_state": state,
            "failed_components": failed,
            "moonraker_version": "v0.11.0"
        }})
    }

    fn printer_info(state: &str, message: &str) -> Value {
        json!({"result": {
            "app": "Klipper", "hostname": "trident",
            "state": state, "state_message": message
        }})
    }

    #[tokio::test]
    async fn health_reads_klippy_state_from_the_endpoint_that_has_it() {
        let fork = Fork::new(&[
            ("/server/info", klippy("ready", true, &[])),
            ("/printer/info", printer_info("ready", "Printer is ready")),
        ]);
        let h = health(&fork, &printer()).await;
        assert!(h.ok(), "{h:?}");
        assert_eq!(h.klippy_state, "ready");
        assert!(
            fork.paths().iter().any(|p| p == "/server/info"),
            "{:?}",
            fork.paths()
        );
        // The happy path is one request. `/printer/info` only matters when there
        // is something to explain.
        assert!(
            !fork.paths().iter().any(|p| p.starts_with("/printer/info")),
            "healthy printers should not cost two round trips: {:?}",
            fork.paths()
        );
    }

    #[tokio::test]
    async fn a_state_from_the_wrong_endpoint_is_not_health() {
        // `/printer/info` answers `state`, never `klippy_state`. If the URL and
        // the field name are ever swapped again this fails instead of printing
        // "klipper is unknown" about a printer that is fine.
        let fork = Fork::new(&[("/printer/info", printer_info("ready", "Printer is ready"))]);
        let h = health(&fork, &printer()).await;
        assert!(!h.moonraker, "nothing answered at /server/info");
        assert!(!h.ok());
    }

    #[tokio::test]
    async fn a_dead_klipper_is_quoted_verbatim() {
        let fork = Fork::new(&[
            ("/server/info", klippy("shutdown", true, &[])),
            (
                "/printer/info",
                printer_info("shutdown", "Move out of range"),
            ),
        ]);
        let h = health(&fork, &printer()).await;
        assert!(!h.ok());
        assert_eq!(h.state_message.as_deref(), Some("Move out of range"));
        assert!(
            h.problem.unwrap_or_default().contains("Move out of range"),
            "the reason belongs in the summary the UI shows"
        );
    }

    #[tokio::test]
    async fn moonraker_up_with_klipper_gone_is_not_ready() {
        let fork = Fork::new(&[("/server/info", klippy("ready", false, &[]))]);
        let h = health(&fork, &printer()).await;
        assert!(h.moonraker, "the server is up");
        assert!(!h.ok(), "but klipper is not connected");
        assert!(h.problem.unwrap_or_default().contains("not connected"));
    }

    #[tokio::test]
    async fn failed_components_are_a_problem_even_when_klipper_is_ready() {
        let fork = Fork::new(&[(
            "/server/info",
            klippy("ready", true, &["camera", "spoolman"]),
        )]);
        let h = health(&fork, &printer()).await;
        assert!(!h.ok());
        assert!(h.problem.unwrap_or_default().contains("spoolman"));
    }

    #[tokio::test]
    async fn the_file_listing_uses_the_directory_endpoint_and_keeps_the_prefix() {
        let fork = Fork::new(&[
            (
                "/server/files/directory",
                json!({"result": {
                    "dirs": [{"dirname": "tests"}, {"dirname": ".thumbs"}],
                    "files": [
                        {"filename": "a.gcode", "size": 2048, "modified": 2.0},
                        {"filename": "timelapse.mp4", "size": 9, "modified": 3.0}
                    ]
                }}),
            ),
            (
                "/server/files/directory?root=gcodes&dir=tests",
                json!({"result": {"dirs": [], "files": [
                    {"filename": "b.gcode", "size": 1024, "modified": 1.0}
                ]}}),
            ),
        ]);
        let files = list_gcodes(&fork, &printer()).await;
        let names: Vec<&str> = files.iter().map(|f| f.filename.as_str()).collect();
        // Newest first across directories, videos dropped, hidden folders never
        // asked for, and a nested file named by its path from `gcodes/` — because
        // that is what the download endpoint needs.
        assert_eq!(names, vec!["a.gcode", "tests/b.gcode"], "{names:?}");
        assert!(
            !fork.paths().iter().any(|p| p.contains(".thumbs")),
            "{:?}",
            fork.paths()
        );
    }

    #[tokio::test]
    async fn a_flat_list_is_read_even_though_the_fork_renamed_the_field() {
        // Kalico: no `directory` endpoint answer, `path` instead of `filename`,
        // and no parsed metadata at all.
        let fork = Fork::new(&[(
            "/server/files/list",
            json!({"result": [
                {"path": "00_clamp.gcode", "size": 12975053, "modified": 1708984497.27},
                {"path": "big_print.gcode", "size": 31323088, "modified": 1749253796.81}
            ]}),
        )]);
        let files = list_gcodes(&fork, &printer()).await;
        assert_eq!(
            files
                .iter()
                .map(|f| f.filename.as_str())
                .collect::<Vec<_>>(),
            vec!["big_print.gcode", "00_clamp.gcode"]
        );
        assert_eq!(files[0].size, 31323088);
        assert!(
            files[0].slicer.is_none(),
            "this shape has no metadata, so none is invented"
        );
    }

    #[tokio::test]
    async fn the_legacy_root_array_still_lists() {
        let fork = Fork::new(&[(
            "/server/files/gcodes",
            json!({"result": [
                {"filename": "old.gcode", "size": 10, "modified": 5.0, "nozzle_diameter": 0.4}
            ]}),
        )]);
        let files = list_gcodes(&fork, &printer()).await;
        assert_eq!(files.len(), 1);
        assert_eq!(
            files[0].nozzle_diameter,
            vec![0.4],
            "a bare number where an array is declared"
        );
    }

    fn job(id: &str, name: &str, started: f64, used: f64) -> Value {
        json!({
            "job_id": id,
            "filename": name,
            "status": "completed",
            "exists": true,
            "start_time": started,
            "end_time": started + 600.0,
            "print_duration": 540.0,
            "total_duration": 600.0,
            "filament_used": used,
            "metadata": {"layer_count": 120.0, "layer_height": 0.2, "nozzle_diameter": 0.4}
        })
    }

    #[tokio::test]
    async fn moonraker_history_reports_the_size_of_the_archive() {
        let fork = Fork::new(&[(
            "/server/history/jobs",
            json!({"result": {"count": 41, "jobs": [job("1", "a.gcode", 10.0, 214.0), job("2", "b.gcode", 9.0, 80.0)]}}),
        )]);
        let page = history(&fork, &printer(), 2, 0).await.unwrap();
        assert_eq!(page.jobs.len(), 2);
        assert_eq!(page.total, 41);
        assert!(page.has_more);
        assert_eq!(
            page.jobs[0].filament_mm, 214.0,
            "the wire name is filament_used"
        );
        assert_eq!(page.jobs[0].layer_count, 120.0, "nested under metadata");
        assert!(
            fork.paths()
                .iter()
                .any(|p| p.contains("order_by=start_time")),
            "{:?}",
            fork.paths()
        );
    }

    #[tokio::test]
    async fn kalico_history_is_found_at_the_other_url_and_pages_with_start() {
        let fork = Fork::new(&[(
            "/server/history/list",
            json!({"result": {"count": 2, "jobs": [job("3", "c.gcode", 8.0, 10.0), job("4", "d.gcode", 7.0, 20.0)]}}),
        )]);
        let page = history(&fork, &printer(), 2, 0).await.unwrap();
        assert_eq!(page.jobs.len(), 2);
        assert_eq!(
            page.total, 0,
            "a count equal to the page is the page, not the archive"
        );
        assert!(page.has_more, "a full page means ask again");
        assert!(
            fork.paths().iter().any(|p| p.contains("start=0")),
            "{:?}",
            fork.paths()
        );
        let second = history(&fork, &printer(), 2, 2).await.unwrap();
        assert_eq!(second.offset, 2);
        assert!(
            fork.paths().iter().any(|p| p.contains("start=2")),
            "offset must become start=, or load more repeats the same five prints: {:?}",
            fork.paths()
        );
    }

    #[tokio::test]
    async fn a_short_page_ends_the_history_without_asking_again() {
        let fork = Fork::new(&[(
            "/server/history/list",
            json!({"result": {"count": 1, "jobs": [job("5", "e.gcode", 6.0, 1.0)]}}),
        )]);
        let page = history(&fork, &printer(), 2, 0).await.unwrap();
        assert!(!page.has_more);
    }

    #[tokio::test]
    async fn a_printer_with_no_history_names_the_documented_endpoint() {
        let fork = Fork::new(&[]);
        let err = history(&fork, &printer(), 5, 0)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("/server/history/jobs"), "{err}");
    }

    #[tokio::test]
    async fn searching_pages_until_the_server_stops_returning() {
        // Kalico never reports a total, so the search loop has to page on page
        // fullness and stop on a short page rather than on `offset >= total`,
        // which is true after the first call when count==limit.
        let jobs: Vec<Value> = (0..50)
            .map(|i| {
                job(
                    &format!("{i:04}"),
                    &format!("print-{i}.gcode"),
                    100.0 - i as f64,
                    5.0,
                )
            })
            .collect();
        let fork = Fork::new(&[
            (
                "/server/history/list?limit=50&start=50",
                json!({"result": {"count": 0, "jobs": []}}),
            ),
            (
                "/server/history/list",
                json!({"result": {"count": 50, "jobs": jobs}}),
            ),
        ]);
        let found = search_history(&fork, &printer(), "print-49", 200)
            .await
            .unwrap();
        assert_eq!(
            found.searched, 50,
            "all of a history shorter than the bound"
        );
        let found = found.jobs;
        assert_eq!(
            found.len(),
            1,
            "{:?}",
            found.iter().map(|j| &j.filename).collect::<Vec<_>>()
        );
        assert_eq!(found[0].filename, "print-49.gcode");
        assert!(
            fork.paths().iter().any(|p| p.contains("start=50")),
            "the search must page: {:?}",
            fork.paths()
        );
    }

    #[tokio::test]
    async fn a_success_envelope_that_carries_error_null_is_a_success() {
        // Same class as the model client's: a fork that always sends the key made
        // every healthy printer report an error of its own making.
        let fork = Fork::new(&[(
            "/server/info",
            json!({
                "error": null,
                "result": {"klippy_connected": true, "klippy_state": "ready", "failed_components": []}
            }),
        )]);
        let h = health(&fork, &printer()).await;
        assert!(h.ok(), "a null error is not a problem: {h:?}");
    }
}
