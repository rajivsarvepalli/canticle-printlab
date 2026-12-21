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
    // be checked even when the status said fine.
    if let Some(err) = value.get("error") {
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
pub async fn health<M: Moonraker>(m: &M, printer: &Printer) -> Health {
    let base = Health {
        name: printer.name.clone(),
        label: printer.display().to_string(),
        moonraker: false,
        klippy_state: "unknown".into(),
        failed_components: Vec::new(),
        problem: None,
    };
    match m.get_json(printer, "/printer/info").await {
        Ok(v) => {
            let result = v.get("result").cloned().unwrap_or(Value::Null);
            let state = result
                .get("klippy_state")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
                .to_string();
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
            let problem = match state.as_str() {
                "ready" if failed.is_empty() => None,
                "ready" => Some(format!(
                    "{} component(s) failed: {}",
                    failed.len(),
                    failed.join(", ")
                )),
                other => Some(format!("klipper is {other}")),
            };
            Health {
                moonraker: true,
                klippy_state: state,
                failed_components: failed,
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
    /// Nozzle diameters the file was sliced for.
    #[serde(default)]
    pub nozzle_diameter: Vec<f64>,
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
    let mut out = Vec::new();
    let root = printer.gcodes_root.trim_matches('/');
    let start = if root.is_empty() {
        "/server/files/gcodes".to_string()
    } else {
        format!("/server/files/gcodes/{}", encode_path(root))
    };
    // A breadth-first worklist rather than recursion: an `async fn` that awaits
    // itself has no finite layout, and a queue also gives one obvious place to
    // stop. A printer used as a photo archive has thousands of directories.
    let mut queue: std::collections::VecDeque<(String, usize)> = std::collections::VecDeque::new();
    queue.push_back((start, 0));
    let mut listed_dirs = 0usize;
    while let Some((path, depth)) = queue.pop_front() {
        if depth > MAX_DEPTH || out.len() >= MAX_FILES {
            continue;
        }
        let Ok(envelope) = m.get_json(printer, &path).await else {
            continue;
        };
        let Some(result) = envelope.get("result") else {
            continue;
        };
        if let Some(files) = result.get("files").and_then(Value::as_array) {
            for f in files {
                // Some versions report directories among the files, and a
                // directory has no size to analyze.
                if f.get("type").and_then(Value::as_str) == Some("dir") {
                    continue;
                }
                if let Ok(g) = serde_json::from_value::<GcodeFile>(f.clone()) {
                    if out.len() < MAX_FILES {
                        out.push(g);
                    }
                }
            }
        }
        if let Some(dirs) = result.get("dirs").and_then(Value::as_array) {
            for d in dirs {
                let Some(name) = d.get("dirname").and_then(Value::as_str) else {
                    continue;
                };
                if listed_dirs >= 40 {
                    break;
                }
                listed_dirs += 1;
                queue.push_back((format!("{path}/{name}"), depth + 1));
            }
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
    /// Filament advanced, mm.
    #[serde(default)]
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
    /// Jobs the printer has recorded, for "load more".
    pub total: usize,
    /// How many this call skipped, echoed back as the client's cursor.
    pub offset: usize,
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
pub async fn history<M: Moonraker>(
    m: &M,
    printer: &Printer,
    limit: usize,
    offset: usize,
) -> Result<HistoryPage, Error> {
    let limit = limit.clamp(1, 50);
    let path = format!(
        "/server/history/jobs?limit={limit}&offset={offset}&order_by=start_time&order_dir=desc"
    );
    let envelope = m.get_json(printer, &path).await?;
    let result = envelope.get("result").cloned().unwrap_or(Value::Null);
    let total = result.get("count").and_then(Value::as_u64).unwrap_or(0) as usize;
    let jobs = result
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
    Ok(HistoryPage {
        total,
        offset,
        jobs,
    })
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
) -> Result<Vec<PrintJob>, Error> {
    let needle = needle.trim().to_lowercase();
    if needle.is_empty() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    let mut offset = 0usize;
    while offset < max {
        let page = history(m, printer, 50, offset).await?;
        if page.jobs.is_empty() {
            break;
        }
        out.extend(
            page.jobs
                .iter()
                .filter(|j| j.filename.to_lowercase().contains(&needle))
                .cloned(),
        );
        offset += 50;
        if offset >= page.total {
            break;
        }
    }
    Ok(out)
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
        assert_eq!(job.filament_mm, 0.0, "filament_used is a different key");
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
}
