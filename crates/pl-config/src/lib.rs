//! The one config file, and the environment overrides that make a container
//! startable without editing anything.
//!
//! Two ways to configure, deliberately:
//!
//! - **A JSON file** (`config/printlab.example.json`, mounted read-only in the
//!   container) for a fleet of printers with per-printer nozzle/flow limits.
//! - **Environment variables** for the throwaway case where a file mount is
//!   more ceremony than the deployment is worth: `PRINTLAB_PRINTERS`,
//!   `PRINTLAB_LLM_BASE_URL`, `PRINTLAB_MODEL`, `PRINTLAB_LLM_API_KEY`.
//!
//! Env always wins over the file, because the point of putting a secret in the
//! environment is that it does not end up committed next to the file.
//!
//! [`Config`] is the only place a *name* becomes a *URL*. Everything downstream
//! takes a `&Printer`, so a typo fails at load with a message, not as an
//! unexplained connection error at 2 a.m. mid-diagnosis.

pub mod settings;

use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::Path;
use thiserror::Error;

pub use settings::{LlmPatch, Overlay, Registry, Source};

/// Anything wrong with the configuration, or with the environment overlaid on it.
#[derive(Debug, Error)]
pub enum Error {
    /// The file could not be read.
    #[error("read {path}: {source}")]
    Io {
        /// Path that failed.
        path: String,
        /// Underlying OS error.
        source: std::io::Error,
    },
    /// The file is not valid configuration JSON.
    #[error("parse {path}: {source}")]
    Parse {
        /// Path that failed.
        path: String,
        /// serde's message, which names the field.
        source: serde_json::Error,
    },
    /// A value was well-typed but unusable.
    #[error("{0}")]
    Invalid(String),
    /// A named secret's environment variable is not set.
    #[error("{0} is not set (referenced by {1})")]
    MissingSecret(String, String),
}

/// One Klipper printer, reachable over its Moonraker HTTP API.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Printer {
    /// Short id used in URLs and the ledger. Slug-safe: `[a-z0-9-]`.
    pub name: String,
    /// Display name for the UI. Defaults to `name`.
    #[serde(default)]
    pub label: Option<String>,
    /// Moonraker base URL, e.g. `http://192.168.1.50:7125`. This is a *URL*:
    /// no scheme guessing, no implicit ports, no `.local` magic in code.
    pub url: String,
    /// `X-Api-Key` value, when Moonraker's `authorization` component is on.
    /// Prefer `api_key_env` so the key stays out of the file.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Name of an environment variable holding [`Printer::api_key`].
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Only offer G-code under this path within `gcodes/` (e.g. `printlab/`).
    /// Empty means the whole tree.
    #[serde(default = "default_root")]
    pub gcodes_root: String,
    /// Nozzle diameter, mm. Line-width claims are meaningless without it.
    #[serde(default = "default_nozzle")]
    pub nozzle_mm: f64,
    /// Nominal layer height, mm, for the printer's usual profile.
    #[serde(default = "default_layer")]
    pub layer_height_mm: f64,
    /// Filament diameter, mm.
    #[serde(default = "default_filament")]
    pub filament_diameter_mm: f64,
    /// Measured melt ceiling for this hotend, mm³/s. Used to grade the G-code's
    /// requested flow. `None` means "no ceiling known", which the report prints
    /// as an explicit unknown rather than as a silent pass.
    #[serde(default)]
    pub max_volumetric_speed_mm3_s: Option<f64>,
    /// Temperature compensation curve `[[temp, mm3_s], ...]` if one has been
    /// measured; it beats a single flat number because melt power is linear in
    /// head pressure drop, not in the setpoint.
    #[serde(default)]
    pub flow_ceiling_curve: Vec<[f64; 2]>,
    /// Gate on the "start this print" button. Off by default: a service that
    /// can move the toolhead unsupervised is a different risk class than one
    /// that can only read and advise.
    #[serde(default)]
    pub allow_print_start: bool,
}

fn default_root() -> String {
    String::new()
}
fn default_nozzle() -> f64 {
    0.4
}
fn default_layer() -> f64 {
    0.2
}
fn default_filament() -> f64 {
    1.75
}

impl Printer {
    /// Name or label, for headings.
    #[must_use]
    pub fn display(&self) -> &str {
        self.label.as_deref().unwrap_or(&self.name)
    }

    /// Moonraker's base URL with any trailing slash removed.
    #[must_use]
    pub fn base_url(&self) -> &str {
        self.url.trim_end_matches('/')
    }
}

/// Whether two addresses are the same one, give or take case and a trailing
/// slash. A saved key is sent to the address it was saved for and no other.
#[must_use]
pub fn same_address(a: &str, b: &str) -> bool {
    let tidy = |s: &str| s.trim().trim_end_matches('/').to_ascii_lowercase();
    !tidy(a).is_empty() && tidy(a) == tidy(b)
}

/// What a filament's maker says about it: the numbers on the spool or in its
/// data sheet.
///
/// A G-code file carries the profile's temperature range and nothing about
/// speed, and both are whatever the profile's author typed. The maker's own
/// figures are the limit those should be held against, and only a person with
/// the spool in hand has them.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Filament {
    /// The filament profile's name in the slicer, or the start or middle of it:
    /// `ERYONE ASA-CF` covers `ERYONE ASA-CF Black`.
    pub name: String,
    /// The nozzle temperature the maker recommends or tested at, °C.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nozzle_temp_c: Option<f64>,
    /// The fastest the maker says to print it, mm/s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_speed_mm_s: Option<f64>,
}

/// The model endpoint. Speaks the OpenAI **Responses API** (`POST
/// {base_url}/responses`) because that is what current llama.cpp, Ollama,
/// LM Studio and vLLM all expose or can expose, and because it is the shape
/// that carries images plus a JSON schema in one request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Llm {
    /// e.g. `http://192.168.1.90:8000/v1` or `https://api.openai.com/v1`.
    /// A trailing `/responses` is accepted and used verbatim.
    pub base_url: String,
    /// Model id passed to the endpoint.
    pub model: String,
    /// Bearer token. Prefer `api_key_env`.
    #[serde(default)]
    pub api_key: Option<String>,
    /// Name of an environment variable holding [`Llm::api_key`].
    #[serde(default)]
    pub api_key_env: Option<String>,
    /// Sampling temperature. Nonzero *on purpose*: [`Llm::samples`] turns
    /// disagreement into the uncertainty estimate, and temperature 0 makes every
    /// sample identical, which is how a loop gets sold false confidence.
    #[serde(default = "default_temp")]
    pub temperature: f64,
    /// How many independent verdicts to draw and aggregate. 1 disables
    /// agreement; 3 is the minimum worth trusting, 5 is the documented default.
    #[serde(default = "default_samples")]
    pub samples: usize,
    /// `max_output_tokens`. The answer is a few hundred tokens; leaving this
    /// unset lets a small local model ramble until it hits its context limit.
    #[serde(default = "default_max_tokens")]
    pub max_output_tokens: u32,
    /// Per-request wall-clock timeout, seconds. Local servers queue; without a
    /// timeout a busy quantized model looks like a hung web service.
    #[serde(default = "default_timeout")]
    pub timeout_secs: u64,
    /// Ask for structured output with a JSON schema. Servers that do not
    /// implement `text.format` reject the request, so this is switchable; the
    /// parser is lenient either way.
    #[serde(default = "default_true")]
    pub json_schema: bool,
    /// Send the photos. A text-only model cannot see them and errors on
    /// `input_image`, so set this false for those; the numeric evidence still
    /// makes the answer useful, just blinder.
    #[serde(default = "default_true")]
    pub send_images: bool,
    /// Extra text appended to the system instructions, e.g. "this printer has a
    /// 0.6 mm nozzle and runs PETG only".
    #[serde(default)]
    pub notes: Option<String>,
}

fn default_temp() -> f64 {
    0.6
}
fn default_samples() -> usize {
    3
}
fn default_max_tokens() -> u32 {
    2000
}
fn default_timeout() -> u64 {
    180
}
fn default_true() -> bool {
    true
}

impl Llm {
    /// The URL to POST a response request to, given a base that may or may not
    /// already end in `/v1` or `/responses`.
    #[must_use]
    pub fn responses_url(&self) -> String {
        let base = self.base_url().trim_end_matches('/').to_string();
        if base.ends_with("/responses") {
            base
        } else if base.ends_with("/v1") || base.ends_with("/v1/") {
            format!("{base}/responses")
        } else {
            format!("{base}/v1/responses")
        }
    }

    /// Same normalisation, for the models listing used by `printlab doctor`.
    #[must_use]
    pub fn models_url(&self) -> String {
        let base = self.base_url().trim_end_matches('/').to_string();
        if base.ends_with("/responses") {
            base.trim_end_matches("/responses").to_string() + "/models"
        } else if base.ends_with("/v1") {
            format!("{base}/models")
        } else {
            format!("{base}/v1/models")
        }
    }

    /// Moonraker base URL without a trailing slash.
    #[must_use]
    pub fn base_url(&self) -> &str {
        self.base_url.trim_end_matches('/')
    }
}

/// The HTTP surface.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Web {
    /// `host:port`. This computer only by default: there is no sign-in, so
    /// being reachable from the network is something to ask for. The container
    /// image asks for it (`PRINTLAB_BIND`), and its published port decides.
    #[serde(default = "default_bind")]
    pub bind: String,
    /// Most photos accepted per diagnosis.
    #[serde(default = "default_max_images")]
    pub max_images: usize,
    /// Per-image byte cap. Phone JPEGs are ~3 MB; anything above this is a video.
    #[serde(default = "default_max_image_bytes")]
    pub max_image_bytes: usize,
    /// G-code download cap, bytes. A 30 MB file is parsed for features and then
    /// discarded; it is never sent to the model.
    #[serde(default = "default_max_gcode_bytes")]
    pub max_gcode_bytes: usize,
    /// Where reports are kept: a SQLite file beside this path, with the same
    /// name and `.db`. A JSON Lines record at the path itself is read in when
    /// the service starts. `None` keeps nothing.
    #[serde(default = "default_record_path")]
    pub record_path: Option<String>,
    /// Also store uploaded images on disk next to the record, so a corpus can be
    /// rebuilt later. Off by default: photos of your workshop are your business.
    #[serde(default)]
    pub save_images: bool,
}

fn default_bind() -> String {
    "127.0.0.1:8130".into()
}
fn default_max_images() -> usize {
    6
}
fn default_max_image_bytes() -> usize {
    8 * 1024 * 1024
}
fn default_max_gcode_bytes() -> usize {
    64 * 1024 * 1024
}
fn default_record_path() -> Option<String> {
    Some("data/diagnoses.jsonl".into())
}

impl Default for Web {
    fn default() -> Self {
        Self {
            bind: default_bind(),
            max_images: default_max_images(),
            max_image_bytes: default_max_image_bytes(),
            max_gcode_bytes: default_max_gcode_bytes(),
            record_path: default_record_path(),
            save_images: false,
        }
    }
}

/// The whole configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Config {
    /// Every printer the service may talk to. At least one.
    pub printers: Vec<Printer>,
    /// What the makers of the filaments in use say about them.
    #[serde(default)]
    pub filaments: Vec<Filament>,
    /// The model endpoint.
    pub llm: Llm,
    /// HTTP settings.
    #[serde(default)]
    pub web: Web,
    /// Fallback melt ceiling when a printer does not declare one, mm³/s.
    #[serde(default = "default_ceiling")]
    pub flow_ceiling_mm3_s: f64,
}

fn default_ceiling() -> f64 {
    14.0
}

impl Config {
    /// Read the file, then overlay the environment, then validate.
    pub fn load(path: &Path) -> Result<Self, Error> {
        let text = std::fs::read_to_string(path).map_err(|source| Error::Io {
            path: path.display().to_string(),
            source,
        })?;
        let mut cfg = Self::from_json(&text, &path.display().to_string())?;
        cfg.overlay_env(|k| std::env::var(k).ok())?;
        cfg.resolve_secrets(|k| std::env::var(k).ok())?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Parse without touching the environment. Tests and `--config -` use this.
    pub fn from_json(text: &str, origin: &str) -> Result<Self, Error> {
        serde_json::from_str(text).map_err(|source| Error::Parse {
            path: origin.to_string(),
            source,
        })
    }

    /// A working config from the process environment alone.
    pub fn from_env() -> Result<Self, Error> {
        Self::from_env_with(|k| std::env::var(k).ok())
    }

    /// A config from an injected environment, for `docker run` with no mounted file.
    ///
    /// Neither the fleet nor the model endpoint is required, because the console
    /// can supply both: the documented first run of a fresh container is to start
    /// it, open the page, and add printers and the endpoint there. A service that
    /// crash-loops until you edit a file inside it is not configurable from a
    /// browser, which was the whole point of the settings panel. What is missing
    /// is printed at startup and refused, in the same words, by a diagnosis.
    ///
    /// The getter is a parameter rather than `std::env::var` because the runtime
    /// settings layer (`Registry`) resolves the same precedence from values
    /// captured at startup, and a test must be able to drive both.
    pub fn from_env_with<G: Fn(&str) -> Option<String>>(get: G) -> Result<Self, Error> {
        let get = |k: &str| get(k).filter(|v| !v.trim().is_empty());
        let printers = get("PRINTLAB_PRINTERS").unwrap_or_default();
        let llm_url = get("PRINTLAB_LLM_BASE_URL").unwrap_or_default();
        let mut cfg = Self {
            printers: parse_printers(&printers)?,
            filaments: Vec::new(),
            llm: Llm {
                base_url: llm_url,
                model: get("PRINTLAB_MODEL").unwrap_or_else(|| "gpt-4o".into()),
                api_key: get("PRINTLAB_LLM_API_KEY"),
                api_key_env: None,
                temperature: default_temp(),
                samples: default_samples(),
                max_output_tokens: default_max_tokens(),
                timeout_secs: default_timeout(),
                json_schema: get("PRINTLAB_LLM_JSON_SCHEMA")
                    .map(|v| parse_bool(&v))
                    .unwrap_or(true),
                send_images: get("PRINTLAB_LLM_IMAGES")
                    .map(|v| parse_bool(&v))
                    .unwrap_or(true),
                notes: get("PRINTLAB_LLM_NOTES"),
            },
            web: Web::default(),
            flow_ceiling_mm3_s: default_ceiling(),
        };
        if let Some(bind) =
            get("PRINTLAB_BIND").or_else(|| get("PORT").map(|p| format!("0.0.0.0:{p}")))
        {
            cfg.web.bind = bind;
        }
        // Everything else — samples, temperature, record path, the printer list —
        // goes through the same overlay a file config gets, so
        // `docker run -e PRINTLAB_RECORD=off` behaves the same either way.
        cfg.overlay_env(get)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// File-or-env: the documented startup path for the server and the CLI.
    ///
    /// A missing file is only fatal if the environment cannot carry the config
    /// on its own; then the error names both possibilities.
    pub fn load_or_env(path: Option<&Path>) -> Result<Self, Error> {
        match path {
            Some(p) if p.exists() => Self::load(p),
            Some(p) => Self::from_env().map_err(|env_err| {
                Error::Invalid(format!("no config at {} ({env_err})", p.display()))
            }),
            None => Self::from_env(),
        }
    }

    /// Apply `PRINTLAB_*` overrides. `get` is injected so the merge is testable
    /// without mutating the process environment.
    pub fn overlay_env<G: Fn(&str) -> Option<String>>(&mut self, get: G) -> Result<(), Error> {
        if let Some(v) = get("PRINTLAB_LLM_BASE_URL").filter(|v| !v.trim().is_empty()) {
            self.llm.base_url = v;
        }
        if let Some(v) = get("PRINTLAB_MODEL").filter(|v| !v.trim().is_empty()) {
            self.llm.model = v;
        }
        if let Some(v) = get("PRINTLAB_LLM_API_KEY").filter(|v| !v.trim().is_empty()) {
            self.llm.api_key = Some(v);
            self.llm.api_key_env = None;
        }
        if let Some(v) = get("PRINTLAB_SAMPLES").filter(|v| !v.trim().is_empty()) {
            self.llm.samples = v
                .parse()
                .map_err(|_| Error::Invalid(format!("PRINTLAB_SAMPLES: not a number: {v}")))?;
        }
        if let Some(v) = get("PRINTLAB_TEMPERATURE").filter(|v| !v.trim().is_empty()) {
            self.llm.temperature = v
                .parse()
                .map_err(|_| Error::Invalid(format!("PRINTLAB_TEMPERATURE: not a number: {v}")))?;
        }
        if let Some(v) = get("PRINTLAB_TIMEOUT_SECS").filter(|v| !v.trim().is_empty()) {
            self.llm.timeout_secs = v
                .parse()
                .map_err(|_| Error::Invalid(format!("PRINTLAB_TIMEOUT_SECS: not a number: {v}")))?;
        }
        if let Some(v) = get("PRINTLAB_LLM_JSON_SCHEMA") {
            self.llm.json_schema = parse_bool(&v);
        }
        if let Some(v) = get("PRINTLAB_LLM_IMAGES") {
            self.llm.send_images = parse_bool(&v);
        }
        if let Some(v) = get("PRINTLAB_BIND").filter(|v| !v.trim().is_empty()) {
            self.web.bind = v;
        } else if let Some(v) = get("PORT").filter(|v| !v.trim().is_empty()) {
            self.web.bind = format!("0.0.0.0:{v}");
        }
        if let Some(v) = get("PRINTLAB_RECORD").filter(|v| !v.trim().is_empty()) {
            self.web.record_path = if parse_bool(&v) || v.eq_ignore_ascii_case("off") {
                None
            } else {
                Some(v)
            };
        }
        if let Some(v) = get("PRINTLAB_SAVE_IMAGES") {
            self.web.save_images = parse_bool(&v);
        }
        if let Some(v) = get("PRINTLAB_PRINTERS").filter(|v| !v.trim().is_empty()) {
            // The environment replaces the list rather than appending: a
            // container's printer set should be reproducible from its env.
            self.printers = parse_printers(&v)?;
        }
        Ok(())
    }

    /// Move `*_env` secret references into their values, so nothing downstream
    /// has to know which indirection was used.
    pub fn resolve_secrets<G: Fn(&str) -> Option<String>>(&mut self, get: G) -> Result<(), Error> {
        if let Some(var) = self.llm.api_key_env.clone() {
            let value = get(&var)
                .filter(|v| !v.trim().is_empty())
                .ok_or_else(|| Error::MissingSecret(var.clone(), "llm.api_key_env".into()))?;
            self.llm.api_key = Some(value);
            self.llm.api_key_env = None;
        }
        for p in &mut self.printers {
            if let Some(var) = p.api_key_env.clone() {
                let value = get(&var).filter(|v| !v.trim().is_empty()).ok_or_else(|| {
                    Error::MissingSecret(
                        var.clone(),
                        format!("printer {name}.api_key_env", name = p.name),
                    )
                })?;
                p.api_key = Some(value);
                p.api_key_env = None;
            }
        }
        Ok(())
    }

    /// What a diagnosis would need that is not there yet, in words that belong on
    /// a page and in a log line. Empty means the service can answer a question.
    ///
    /// This exists so "boot the container, then configure it from the browser" is
    /// a supported path instead of a crash loop, without the service ever
    /// pretending it can help before it can.
    #[must_use]
    pub fn unconfigured(&self) -> Vec<&'static str> {
        let mut missing = Vec::new();
        if self.printers.is_empty() {
            missing.push("no printers yet — add one under settings");
        }
        if self.llm.base_url.trim().is_empty() || self.llm.model.trim().is_empty() {
            missing.push("no model endpoint yet — set the base URL and model under settings");
        }
        missing
    }

    /// Whether a diagnosis could run right now.
    #[must_use]
    pub fn ready(&self) -> bool {
        self.unconfigured().is_empty()
    }

    /// Reject configurations that would fail later, in a worse place.
    pub fn validate(&self) -> Result<(), Error> {
        // An empty fleet is a valid way to *boot* — that is what a fresh container
        // looks like before anyone has opened the console. It is not a valid way
        // to answer a question; `unconfigured` is where that is stated, so the
        // startup log and the API say the same thing.
        let mut seen: Vec<&str> = Vec::new();
        for p in &self.printers {
            if !seen.contains(&p.name.as_str()) {
                seen.push(&p.name);
            } else {
                return Err(Error::Invalid(format!(
                    "duplicate printer name {:#?}",
                    p.name
                )));
            }
            check_slug(&p.name)?;
            check_printer_url(&p.url)?;
            if p.nozzle_mm <= 0.0 || p.nozzle_mm > 2.0 {
                return Err(Error::Invalid(format!(
                    "printer {}: nozzle_mm {} is not a nozzle diameter",
                    p.name, p.nozzle_mm
                )));
            }
            if p.layer_height_mm <= 0.0 || p.layer_height_mm > 1.0 {
                return Err(Error::Invalid(format!(
                    "printer {}: layer_height_mm {} is not a layer height",
                    p.name, p.layer_height_mm
                )));
            }
            if p.filament_diameter_mm <= 0.0 {
                return Err(Error::Invalid(format!(
                    "printer {}: filament_diameter_mm must be positive",
                    p.name
                )));
            }
            if let Some(c) = p.max_volumetric_speed_mm3_s {
                if c <= 0.0 || !c.is_finite() {
                    return Err(Error::Invalid(format!(
                        "printer {}: max_volumetric_speed_mm3_s {} is not a flow rate",
                        p.name, c
                    )));
                }
            }
            // A curve point is a temperature and what the hotend melts there.
            // A zero or a negative one would make every move a fault.
            for [temp, flow] in &p.flow_ceiling_curve {
                let real = |v: &f64| v.is_finite() && *v > 0.0;
                if !real(temp) || !real(flow) {
                    return Err(Error::Invalid(format!(
                        "printer {}: flow_ceiling_curve point [{temp}, {flow}] is not a temperature and a flow rate",
                        p.name
                    )));
                }
            }
        }
        for (i, f) in self.filaments.iter().enumerate() {
            let name = f.name.trim().to_lowercase();
            if name.is_empty() {
                return Err(Error::Invalid("a filament needs its profile's name".into()));
            }
            if self.filaments[..i]
                .iter()
                .any(|o| o.name.trim().to_lowercase() == name)
            {
                return Err(Error::Invalid(format!("duplicate filament {:?}", f.name)));
            }
            if f.nozzle_temp_c
                .is_some_and(|t| !(150.0..=500.0).contains(&t))
            {
                return Err(Error::Invalid(format!(
                    "filament {}: its nozzle temperature is between 150 and 500 °C",
                    f.name
                )));
            }
            if f.max_speed_mm_s
                .is_some_and(|s| !(1.0..=2000.0).contains(&s))
            {
                return Err(Error::Invalid(format!(
                    "filament {}: its top speed is between 1 and 2000 mm/s",
                    f.name
                )));
            }
        }
        // An endpoint is optional at boot (the console sets it), but a half-set
        // one is a mistake worth naming: URL with no model means nobody chose
        // which model to ask.
        if !self.llm.base_url.trim().is_empty() {
            check_url(&self.llm.base_url)?;
            if self.llm.model.trim().is_empty() {
                return Err(Error::Invalid(
                    "llm.base_url is set but llm.model is empty; name the model to use".into(),
                ));
            }
        }
        if self.llm.samples == 0 || self.llm.samples > 9 {
            return Err(Error::Invalid(
                "llm.samples must be 1..=9; 1 disables agreement, more is just slower".into(),
            ));
        }
        if !(0.0..=2.0).contains(&self.llm.temperature) {
            return Err(Error::Invalid(
                "llm.temperature must be in 0.0..=2.0".into(),
            ));
        }
        if self.llm.timeout_secs < 5 {
            return Err(Error::Invalid("llm.timeout_secs below 5 is a race".into()));
        }
        if self.web.bind.split(':').count() < 2 || self.web.bind.ends_with(':') {
            return Err(Error::Invalid(format!(
                "web.bind {:#?} is not host:port",
                self.web.bind
            )));
        }
        if self.web.max_images == 0 || self.web.max_images > 12 {
            return Err(Error::Invalid(
                "web.max_images must be 1..=12; a dozen photos is a model's attention span".into(),
            ));
        }
        if self.web.max_image_bytes < 64 * 1024 {
            return Err(Error::Invalid(
                "web.max_image_bytes below 64 KiB rejects real photos".into(),
            ));
        }
        if !(0.5..=100.0).contains(&self.flow_ceiling_mm3_s) {
            return Err(Error::Invalid(
                "flow_ceiling_mm3_s outside 0.5..=100 is not a hotend".into(),
            ));
        }
        Ok(())
    }

    /// A configuration that talks to nothing, for `printlab diagnose --no-llm`
    /// and for tests. `validate()` wants a printer, so this carries a placeholder
    /// on a port nothing listens on: it can be passed around without ever being
    /// reached.
    #[must_use]
    pub fn offline() -> Self {
        Self {
            printers: vec![Printer {
                name: "none".into(),
                label: Some("(no printer)".into()),
                url: "http://127.0.0.1:1".into(),
                api_key: None,
                api_key_env: None,
                gcodes_root: String::new(),
                nozzle_mm: default_nozzle(),
                layer_height_mm: default_layer(),
                filament_diameter_mm: default_filament(),
                max_volumetric_speed_mm3_s: None,
                flow_ceiling_curve: Vec::new(),
                allow_print_start: false,
            }],
            filaments: Vec::new(),
            llm: Llm {
                base_url: "http://127.0.0.1:1/v1".into(),
                model: "none".into(),
                api_key: None,
                api_key_env: None,
                temperature: default_temp(),
                samples: 1,
                max_output_tokens: default_max_tokens(),
                timeout_secs: default_timeout(),
                json_schema: true,
                send_images: true,
                notes: None,
            },
            web: Web::default(),
            flow_ceiling_mm3_s: default_ceiling(),
        }
    }

    /// Look one up by name.
    #[must_use]
    pub fn printer(&self, name: &str) -> Option<&Printer> {
        self.printers.iter().find(|p| p.name == name)
    }

    /// The maker's figures for a filament profile: the entry whose name is in
    /// the profile's, and the longest of them when there are several.
    #[must_use]
    pub fn filament_for(&self, profile: &str) -> Option<&Filament> {
        let profile = profile.trim().trim_matches('"').to_lowercase();
        self.filaments
            .iter()
            .filter(|f| profile.contains(&f.name.trim().to_lowercase()))
            .max_by_key(|f| f.name.trim().len())
    }

    /// The melt ceiling to grade `printer`'s G-code against, plus whether it came
    /// from a measurement or from the fallback. The distinction is reported to
    /// the model on purpose: an assumed ceiling makes the flow verdict weaker.
    ///
    /// A printer with a measured curve and no flat number beside it is measured
    /// too. Its one number, for a file that states no temperature, is the
    /// least the curve gives: the cautious reading.
    #[must_use]
    pub fn ceiling_for(&self, printer: &Printer) -> (f64, bool) {
        let least = printer
            .flow_ceiling_curve
            .iter()
            .map(|[_, flow]| *flow)
            .fold(f64::INFINITY, f64::min);
        match printer.max_volumetric_speed_mm3_s {
            Some(c) => (c, true),
            None if least.is_finite() => (least, true),
            None => (self.flow_ceiling_mm3_s, false),
        }
    }

    /// A copy of the config with every secret replaced by `"***"`, safe to log
    /// or serve to the browser.
    #[must_use]
    pub fn redacted(&self) -> serde_json::Value {
        let mut v = serde_json::to_value(self).unwrap_or(serde_json::Value::Null);
        fn scrub(node: &mut serde_json::Value) {
            match node {
                serde_json::Value::Object(map) => {
                    for (k, val) in map.iter_mut() {
                        if k == "api_key" && !val.is_null() {
                            *val = serde_json::Value::String("***".into());
                        } else {
                            scrub(val);
                        }
                    }
                }
                serde_json::Value::Array(items) => items.iter_mut().for_each(scrub),
                other => *other = other.clone(),
            }
        }
        // `api_key` is only ever present because it was set; say so as a bool so
        // the UI can show "key configured" without holding the key.
        if let Some(llm) = v.get_mut("llm") {
            if let Some(map) = llm.as_object_mut() {
                let set = map.get("api_key").map(|k| !k.is_null()).unwrap_or(false);
                map.insert("api_key_set".to_string(), serde_json::Value::Bool(set));
                map.remove("api_key");
                map.remove("api_key_env");
            }
        }
        if let Some(printers) = v.get_mut("printers").and_then(|p| p.as_array_mut()) {
            for p in printers {
                if let Some(map) = p.as_object_mut() {
                    let set = map.get("api_key").map(|k| !k.is_null()).unwrap_or(false);
                    map.insert("api_key_set".to_string(), serde_json::Value::Bool(set));
                    map.remove("api_key");
                    map.remove("api_key_env");
                }
            }
        }
        scrub(&mut v);
        v
    }
}

impl fmt::Display for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "printlab config")?;
        for p in &self.printers {
            writeln!(
                f,
                "  printer {:<16} {}  nozzle {} mm, ceiling {}{}",
                p.name,
                p.base_url(),
                p.nozzle_mm,
                p.max_volumetric_speed_mm3_s
                    .map(|c| format!("{c} mm³/s"))
                    .unwrap_or_else(|| "unknown".into()),
                if p.allow_print_start {
                    ", print-start ENABLED"
                } else {
                    ""
                }
            )?;
        }
        write!(
            f,
            "  llm     {:<16} {}  samples {} @ T{}, images {}",
            self.llm.model,
            self.llm.responses_url(),
            self.llm.samples,
            self.llm.temperature,
            if self.llm.send_images { "on" } else { "off" }
        )
    }
}

/// Parse `name=url,name2=url2` — the env-var form of the printer list. A bare
/// URL with no `=` gets a generated name so a single-printer container can be
/// one environment variable.
pub fn parse_printers(spec: &str) -> Result<Vec<Printer>, Error> {
    let mut out = Vec::new();
    for (i, chunk) in spec
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .enumerate()
    {
        let (name, url) = match chunk.split_once('=') {
            Some((n, u)) => (n.trim().to_string(), u.trim().to_string()),
            None if chunk.starts_with("http://") || chunk.starts_with("https://") => {
                (format!("printer-{}", i + 1), chunk.to_string())
            }
            None => {
                return Err(Error::Invalid(format!(
                    "PRINTLAB_PRINTERS entry {chunk:#?}: expected name=url"
                )));
            }
        };
        let url = normalize_printer_url(&url);
        out.push(Printer {
            name,
            label: None,
            url,
            api_key: None,
            api_key_env: None,
            gcodes_root: String::new(),
            nozzle_mm: default_nozzle(),
            layer_height_mm: default_layer(),
            filament_diameter_mm: default_filament(),
            max_volumetric_speed_mm3_s: None,
            flow_ceiling_curve: Vec::new(),
            allow_print_start: false,
        });
    }
    // A blank list means "no printers", which is a bootable state now that the
    // console can add them; a malformed entry is still an error.
    Ok(out)
}

/// Add the scheme and Moonraker's default port when the operator left them off,
/// because `192.168.1.50` typed into a config field means exactly one thing here.
#[must_use]
pub fn normalize_printer_url(raw: &str) -> String {
    let raw = raw.trim().trim_end_matches('/');
    if raw.starts_with("http://") || raw.starts_with("https://") {
        return raw.to_string();
    }
    let host = raw.trim_end_matches('/');
    if host.contains(':') && host.rsplit(':').next().is_some_and(|p| !p.is_empty()) {
        // Already carries a port: `192.168.1.50:7125`.
        return format!("http://{host}");
    }
    format!("http://{host}:7125")
}

fn check_slug(name: &str) -> Result<(), Error> {
    if name.is_empty() {
        return Err(Error::Invalid("printer name is empty".into()));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '-' | '_' | '.'))
    {
        return Err(Error::Invalid(format!(
            "printer name {name:#?}: use [a-z0-9._-], it appears in URLs and file names"
        )));
    }
    Ok(())
}

/// Any absolute HTTP URL, path allowed. A model endpoint legitimately carries
/// one (`http://host:8000/v1`).
fn check_url(url: &str) -> Result<(), Error> {
    let rest = url.trim();
    for scheme in ["http://", "https://"] {
        if let Some(host) = rest.strip_prefix(scheme) {
            if host.trim_end_matches('/').is_empty() {
                return Err(Error::Invalid(format!("{url:#?} has no host")));
            }
            return Ok(());
        }
    }
    Err(Error::Invalid(format!(
        "{url:#?}: expected an absolute http:// or https:// URL"
    )))
}

/// A Moonraker base, which must not carry a path: every endpoint is appended to
/// it, so a stray `/printer` becomes `/printer/printer/info`.
fn check_printer_url(url: &str) -> Result<(), Error> {
    check_url(url)?;
    let rest = url.trim().trim_end_matches('/');
    let host = rest
        .strip_prefix("http://")
        .or_else(|| rest.strip_prefix("https://"))
        .unwrap_or(rest);
    if host.contains('/') {
        return Err(Error::Invalid(format!(
            "{url:#?}: give the printer's base URL only, not a path"
        )));
    }
    Ok(())
}

fn parse_bool(v: &str) -> bool {
    matches!(
        v.trim().to_ascii_lowercase().as_str(),
        "1" | "true" | "yes" | "on"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const MINIMAL: &str = r#"{
        "printers": [{"name": "voron", "url": "http://192.168.1.50:7125"}],
        "llm": {"base_url": "http://10.0.0.9:8000/v1", "model": "qwen2.5-vl"}
    }"#;

    fn cfg() -> Config {
        Config::from_json(MINIMAL, "test").unwrap()
    }

    #[test]
    fn a_minimal_file_is_enough() {
        let c = cfg();
        c.validate().expect("valid");
        assert_eq!(c.printers[0].display(), "voron");
        assert_eq!(c.printers[0].nozzle_mm, 0.4);
        assert_eq!(c.llm.samples, 3, "agreement is on by default");
        assert!(c.llm.send_images);
    }

    #[test]
    fn responses_url_accepts_every_shape_people_paste_in() {
        let mut c = cfg();
        for (base, want) in [
            ("http://h:8000", "http://h:8000/v1/responses"),
            ("http://h:8000/", "http://h:8000/v1/responses"),
            ("http://h:8000/v1", "http://h:8000/v1/responses"),
            ("http://h:8000/v1/", "http://h:8000/v1/responses"),
            (
                "https://api.openai.com/v1",
                "https://api.openai.com/v1/responses",
            ),
            ("http://h:8000/v1/responses", "http://h:8000/v1/responses"),
        ] {
            c.llm.base_url = base.into();
            assert_eq!(c.llm.responses_url(), want, "base {base}");
            assert!(c.llm.models_url().ends_with("/models"), "models for {base}");
        }
    }

    #[test]
    fn env_overrides_beat_the_file() {
        let mut c = cfg();
        c.overlay_env(|k| match k {
            "PRINTLAB_MODEL" => Some("llava:34b".into()),
            "PRINTLAB_LLM_BASE_URL" => Some("http://elsewhere:1234/v1".into()),
            "PRINTLAB_LLM_API_KEY" => Some("sk-secret".into()),
            "PRINTLAB_SAMPLES" => Some("5".into()),
            "PORT" => Some("9000".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(c.llm.model, "llava:34b");
        assert_eq!(c.llm.base_url, "http://elsewhere:1234/v1");
        assert_eq!(c.llm.api_key.as_deref(), Some("sk-secret"));
        assert_eq!(c.llm.samples, 5);
        assert_eq!(c.web.bind, "0.0.0.0:9000");
    }

    #[test]
    fn an_env_printer_list_replaces_the_file_list() {
        let mut c = cfg();
        c.overlay_env(|k| match k {
            "PRINTLAB_PRINTERS" => Some("a=http://10.0.0.1:7125, b=http://10.0.0.2".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(c.printers.len(), 2);
        assert_eq!(
            c.printers[1].url, "http://10.0.0.2",
            "an explicit scheme is taken literally; only bare hosts get :7125"
        );
        assert_eq!(c.printer("a").unwrap().name, "a");
        assert!(c.printer("voron").is_none());
    }

    #[test]
    fn a_missing_named_secret_fails_loudly_at_load() {
        let text = r#"{
            "printers": [{"name":"v","url":"http://h","api_key_env":"MOONRAKER_KEY"}],
            "llm": {"base_url":"http://l/v1","model":"m","api_key_env":"LLM_KEY"}
        }"#;
        let mut c = Config::from_json(text, "test").unwrap();
        let err = c.resolve_secrets(|_| None).unwrap_err();
        assert!(
            matches!(&err, Error::MissingSecret(v, _) if v == "LLM_KEY"),
            "{err}"
        );
        c.resolve_secrets(|k| match k {
            "LLM_KEY" => Some("k1".into()),
            "MOONRAKER_KEY" => Some("k2".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(c.llm.api_key.as_deref(), Some("k1"));
        assert_eq!(c.printers[0].api_key.as_deref(), Some("k2"));
        assert_eq!(c.printers[0].api_key_env, None, "the reference is consumed");
    }

    #[test]
    fn secrets_never_reach_the_public_view() {
        let mut c = cfg();
        c.llm.api_key = Some("sk-supersecret".into());
        c.printers[0].api_key = Some("moonsecret".into());
        let json = c.redacted().to_string();
        assert!(!json.contains("supersecret"), "{json}");
        assert!(!json.contains("moonsecret"), "{json}");
        assert!(json.contains("\"api_key_set\":true"), "{json}");
    }

    #[test]
    fn a_model_endpoint_may_carry_a_path_but_a_printer_may_not() {
        let mut c = cfg();
        c.llm.base_url = "http://10.0.0.9:8000/v1".into();
        c.validate().expect("/v1 is a base, not a path");
        c.llm.base_url = "http://10.0.0.9:8000/v1/responses".into();
        c.validate().expect("a full endpoint is fine too");
        c.printers[0].url = "http://10.0.0.9/printer".into();
        assert!(
            c.validate().is_err(),
            "a printer base with a path double-prefixes"
        );
    }

    #[test]
    fn nonsense_is_rejected_before_startup() {
        // An empty `printers` list is deliberately absent from these cases: a
        // service with no fleet yet is a fresh container, not a broken one.
        let cases = [
            (
                "{\"printers\":[{\"name\":\"Voron\",\"url\":\"http://h\"}],\"llm\":{\"base_url\":\"http://h\",\"model\":\"m\"}}",
                "case",
            ),
            (
                "{\"printers\":[{\"name\":\"a\",\"url\":\"192.168.1.5\"}],\"llm\":{\"base_url\":\"http://h\",\"model\":\"m\"}}",
                "scheme",
            ),
            (
                "{\"printers\":[{\"name\":\"a\",\"url\":\"http://h/printer\"}],\"llm\":{\"base_url\":\"http://h\",\"model\":\"m\"}}",
                "path",
            ),
            (
                "{\"printers\":[{\"name\":\"a\",\"url\":\"http://h\"},{\"name\":\"a\",\"url\":\"http://i\"}],\"llm\":{\"base_url\":\"http://h\",\"model\":\"m\"}}",
                "dupe",
            ),
        ];
        for (text, why) in cases {
            let c = Config::from_json(text, "test").unwrap();
            let err = c.validate().expect_err(why);
            assert!(matches!(err, Error::Invalid(_)), "{why}: {err}");
        }
    }

    #[test]
    fn sample_counts_outside_one_to_nine_are_a_mistake_not_a_choice() {
        for n in [0, 10] {
            let mut c = cfg();
            c.llm.samples = n;
            assert!(c.validate().is_err(), "samples {n}");
        }
    }

    #[test]
    fn printer_urls_can_be_bare_hosts() {
        assert_eq!(
            normalize_printer_url("192.168.1.5"),
            "http://192.168.1.5:7125"
        );
        assert_eq!(
            normalize_printer_url("voron.local"),
            "http://voron.local:7125"
        );
        assert_eq!(
            normalize_printer_url("10.0.0.5:7126"),
            "http://10.0.0.5:7126"
        );
        assert_eq!(normalize_printer_url("https://h/"), "https://h");
    }

    #[test]
    fn the_bare_url_form_of_the_env_list_needs_no_names() {
        let ps = parse_printers("http://10.0.0.7:7125").unwrap();
        assert_eq!(ps.len(), 1);
        assert_eq!(ps[0].url, "http://10.0.0.7:7125");
        assert_eq!(ps[0].name, "printer-1");
        assert!(parse_printers("nonsense").is_err());
        // Blank is "no printers", not a malformed list: that is what lets a
        // container start empty and be configured from the browser.
        assert!(
            parse_printers("  ").unwrap().is_empty(),
            "blank parses to an empty fleet"
        );
        assert!(parse_printers(",,").unwrap().is_empty());
    }

    #[test]
    fn the_ceiling_reports_whether_it_was_measured() {
        let mut c = cfg();
        assert_eq!(c.ceiling_for(&c.printers[0].clone()), (14.0, false));
        c.printers[0].max_volumetric_speed_mm3_s = Some(21.5);
        assert_eq!(c.ceiling_for(&c.printers[0]), (21.5, true));
        // A curve alone is a measurement, not an assumption.
        c.printers[0].max_volumetric_speed_mm3_s = None;
        c.printers[0].flow_ceiling_curve = vec![[240.0, 21.0], [200.0, 12.0], [260.0, 24.0]];
        assert_eq!(c.ceiling_for(&c.printers[0]), (12.0, true));
        // Beside a flat number, the flat number is the one given.
        c.printers[0].max_volumetric_speed_mm3_s = Some(21.5);
        assert_eq!(c.ceiling_for(&c.printers[0]), (21.5, true));
    }

    #[test]
    fn a_curve_point_must_be_a_temperature_and_a_flow() {
        let mut c = cfg();
        c.printers[0].flow_ceiling_curve = vec![[200.0, 12.0], [240.0, 0.0]];
        let err = c.validate().unwrap_err().to_string();
        assert!(err.contains("flow_ceiling_curve"), "{err}");
        c.printers[0].flow_ceiling_curve = vec![[200.0, 12.0], [240.0, 21.0]];
        c.validate().unwrap();
    }

    #[test]
    fn the_display_summary_is_what_the_container_logs_at_boot() {
        let text = cfg().to_string();
        assert!(text.contains("voron"), "{text}");
        assert!(text.contains("qwen2.5-vl"), "{text}");
        assert!(!text.contains("api"), "no secrets in the banner: {text}");
    }

    #[test]
    fn an_env_only_config_honours_every_override() {
        // This is the container's whole configuration path: no file at all.
        let mut cfg = Config {
            printers: vec![cfg_printer()],
            filaments: vec![],
            llm: cfg().llm,
            web: Web::default(),
            flow_ceiling_mm3_s: 14.0,
        };
        cfg.overlay_env(|k| match k {
            "PRINTLAB_RECORD" => Some("data/live.jsonl".into()),
            "PRINTLAB_SAVE_IMAGES" => Some("on".into()),
            "PRINTLAB_SAMPLES" => Some("5".into()),
            "PRINTLAB_TIMEOUT_SECS" => Some("45".into()),
            "PRINTLAB_TEMPERATURE" => Some("0.2".into()),
            "PRINTLAB_LLM_JSON_SCHEMA" => Some("0".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(cfg.web.record_path.as_deref(), Some("data/live.jsonl"));
        assert!(cfg.web.save_images);
        assert_eq!(cfg.llm.samples, 5);
        assert_eq!(cfg.llm.timeout_secs, 45);
        assert_eq!(cfg.llm.temperature, 0.2);
        assert!(!cfg.llm.json_schema);
        cfg.validate().expect("still valid");

        // `off` turns recording into nothing rather than a file named "off".
        let mut c2 = cfg.clone();
        c2.overlay_env(|k| (k == "PRINTLAB_RECORD").then(|| "off".to_string()))
            .unwrap();
        assert_eq!(c2.web.record_path, None);
    }

    fn cfg_printer() -> Printer {
        Printer {
            name: "a".into(),
            label: None,
            url: "http://h:7125".into(),
            api_key: None,
            api_key_env: None,
            gcodes_root: String::new(),
            nozzle_mm: 0.4,
            layer_height_mm: 0.2,
            filament_diameter_mm: 1.75,
            max_volumetric_speed_mm3_s: None,
            flow_ceiling_curve: vec![],
            allow_print_start: false,
        }
    }

    /// The shipped example is documentation, and documentation rots. This test is
    /// the difference between "the example works" and "someone edited the struct
    /// in March and the README example has been broken since".
    #[test]
    fn the_shipped_example_config_parses_and_validates() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../config/printlab.example.json"
        );
        let text = std::fs::read_to_string(path).expect("config/printlab.example.json must exist");
        let cfg = Config::from_json(&text, path).expect("the example must parse");
        cfg.validate().expect("the example must validate");
        assert_eq!(cfg.printers.len(), 3);
        assert_eq!(cfg.printer("voron").unwrap().nozzle_mm, 0.6);
        assert_eq!(
            cfg.printer("mini").unwrap().api_key_env.as_deref(),
            Some("VORON_MINI_MOONRAKER_KEY")
        );
        assert!(
            cfg.printers.iter().all(|p| !p.allow_print_start),
            "the example must not ship with print-start enabled"
        );
        assert_eq!(cfg.llm.samples, 3);
        assert_eq!(
            cfg.llm.responses_url(),
            "http://192.168.1.90:8000/v1/responses"
        );
        assert_eq!(cfg.web.record_path.as_deref(), Some("data/diagnoses.jsonl"));
        assert!(!cfg.web.save_images, "photo capture stays off by default");
        assert!(
            !text.contains(r#""api_key": """#),
            "no literal secret in the example"
        );
        // A `$comment` key must not break parsing, since the example leans on them.
        assert!(text.contains("$comment"));
    }

    #[test]
    fn the_offline_config_validates_and_holds_no_secrets() {
        let c = Config::offline();
        c.validate().expect("usable as-is");
        assert_eq!(
            c.llm.samples, 1,
            "an offline run has nothing to agree about"
        );
        assert!(c.llm.api_key.is_none());
        assert!(!c.printers[0].allow_print_start);
        assert_eq!(c.ceiling_for(&c.printers[0]), (14.0, false));
    }

    #[test]
    fn bools_have_several_spellings_because_people_type_them() {
        for t in ["1", "true", "TRUE", "yes", "on"] {
            assert!(parse_bool(t), "{t}");
        }
        for f in ["0", "false", "off", "", "nonsense"] {
            assert!(!parse_bool(f), "{f}");
        }
    }
}

#[test]
fn an_empty_environment_is_bootable_but_not_ready() {
    // A container started with nothing in it must come up so the console can
    // be reached; `ready` is what keeps it from pretending it can answer.
    let cfg = Config::from_env_with(|_| None).expect("booting with no env is allowed");
    assert!(cfg.printers.is_empty());
    assert!(!cfg.ready());
    assert_eq!(cfg.unconfigured().len(), 2, "{:?}", cfg.unconfigured());
    cfg.validate().expect("and it validates");

    // Printers alone: the model is still the missing half.
    let cfg = Config::from_env_with(|k| {
        (k == "PRINTLAB_PRINTERS").then(|| "a=http://10.0.0.5:7125".to_string())
    })
    .unwrap();
    assert_eq!(cfg.unconfigured().len(), 1, "{:?}", cfg.unconfigured());
    assert!(cfg.unconfigured()[0].contains("model"));

    // A blank counts as absent, which is how compose writes unset variables.
    let cfg = Config::from_env_with(|k| match k {
        "PRINTLAB_PRINTERS" => Some("  ".into()),
        "PRINTLAB_LLM_BASE_URL" => Some("http://10.0.0.9:8000/v1".into()),
        _ => None,
    })
    .unwrap();
    assert!(cfg.printers.is_empty());

    // A URL with no model is a mistake, not an unconfigured state.
    let mut half = cfg;
    half.llm.model = String::new();
    let err = half.validate().unwrap_err().to_string();
    assert!(err.contains("llm.model"), "{err}");
}

#[test]
fn a_filament_is_found_by_the_name_in_its_profile() {
    let mut c = Config::offline();
    let f = |name: &str, t: f64| Filament {
        name: name.into(),
        nozzle_temp_c: Some(t),
        max_speed_mm_s: None,
    };
    c.filaments = vec![f("ERYONE", 250.0), f("eryone asa-cf", 260.0)];
    c.validate().unwrap();
    let t = |p: &str| c.filament_for(p).and_then(|f| f.nozzle_temp_c);
    assert_eq!(t("ERYONE ASA-CF Black"), Some(260.0), "the closest name");
    assert_eq!(t("\"Eryone PLA\""), Some(250.0));
    assert_eq!(t("Generic ASA"), None);
    c.filaments.push(f(" Eryone ", 240.0));
    assert!(c.validate().is_err(), "twice the same");
    c.filaments = vec![f("x", 26.0)];
    assert!(c.validate().is_err());
    c.filaments = vec![f("  ", 260.0)];
    assert!(c.validate().is_err(), "an empty name is in every profile");
}
