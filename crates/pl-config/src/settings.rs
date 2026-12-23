//! Settings the operator edits at runtime, and the provenance of every value.
//!
//! The config file is mounted read-only in the container and the environment
//! belongs to whoever wrote the compose file. Both are deployment-time. This
//! module is the *use-time* layer: what the web console writes, to
//! `data/settings.json`, inside the writable volume.
//!
//! Precedence, highest first:
//!
//! 1. **the overlay** (`data/settings.json`) — saved from the UI
//! 2. environment (`PRINTLAB_*`)
//! 3. the config file
//! 4. built-in defaults
//!
//! That ordering is a deliberate choice worth stating plainly: saving in the
//! console must take effect, or the console is a lie. It also means a container
//! restart does *not* revert to the compose file — which surprises people — so
//! every field the UI shows carries where its current value came from, and
//! reset deletes the overlay and falls back.
//!
//! Secrets: the model API key is written to the overlay (mode 0600 on unix) and
//! is never returned by a read endpoint. `api_key: Some("")` clears it; absent
//! means leave it alone. That three-way distinction is the reason this is a patch
//! type rather than `Config` itself.

use crate::{Config, Error, Filament, Printer};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// What the UI may change. `None` means "not sent", which is not the same as an
/// empty value — so a partial form cannot wipe a field by omission.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct LlmPatch {
    /// e.g. `http://192.168.1.90:8000/v1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<String>,
    /// Model id offered by that endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Bearer token. Empty string clears it; absent leaves it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    /// Independent verdicts per diagnosis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub samples: Option<usize>,
    /// Sampling temperature.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f64>,
    /// Response token cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_output_tokens: Option<u32>,
    /// Per-request timeout, seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_secs: Option<u64>,
    /// Attach the photos.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub send_images: Option<bool>,
    /// Ask for structured output.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub json_schema: Option<bool>,
    /// Fleet notes appended to the system prompt.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
}

/// The overlay document.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
pub struct Overlay {
    /// Replaces the whole printer list when present. Printers are edited as a
    /// set, because a partial list is never what "save" should mean.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub printers: Option<Vec<Printer>>,
    /// Printers whose measured ceiling curve is to be removed. An instruction,
    /// not a setting: a curve that is merely not sent is kept, so taking one
    /// away has to be said. Never written to the file.
    #[serde(default, skip_serializing)]
    pub clear_curves: Vec<String>,
    /// Replaces the whole filament list when present, like the printers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filaments: Option<Vec<Filament>>,
    /// The model endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub llm: Option<LlmPatch>,
    /// Written so a hand-opened file explains itself.
    #[serde(rename = "$comment", default)]
    pub comment: Option<String>,
}

impl Overlay {
    /// The note every written overlay carries.
    pub const NOTE: &'static str = "Written by the printlab web console. This file \
        overrides config/printlab.json and the PRINTLAB_* environment. Delete it \
        (or press Reset in Settings) to fall back to them. It may contain an API \
        key: keep it out of version control.";

    /// Apply onto a loaded config.
    pub fn apply(&self, cfg: &mut Config) {
        if let Some(printers) = &self.printers {
            cfg.printers = printers.clone();
        }
        if let Some(filaments) = &self.filaments {
            cfg.filaments = filaments.clone();
        }
        let Some(llm) = &self.llm else {
            return;
        };
        if let Some(v) = &llm.base_url {
            cfg.llm.base_url = v.clone();
        }
        if let Some(v) = &llm.model {
            cfg.llm.model = v.clone();
        }
        match &llm.api_key {
            // An explicit value replaces both the literal key and any
            // `api_key_env` reference; "" removes both.
            Some(v) if v.is_empty() => {
                cfg.llm.api_key = None;
                cfg.llm.api_key_env = None;
            }
            Some(v) => {
                cfg.llm.api_key = Some(v.clone());
                cfg.llm.api_key_env = None;
            }
            None => {}
        }
        if let Some(v) = llm.samples {
            cfg.llm.samples = v;
        }
        if let Some(v) = llm.temperature {
            cfg.llm.temperature = v;
        }
        if let Some(v) = llm.max_output_tokens {
            cfg.llm.max_output_tokens = v;
        }
        if let Some(v) = llm.timeout_secs {
            cfg.llm.timeout_secs = v;
        }
        if let Some(v) = llm.send_images {
            cfg.llm.send_images = v;
        }
        if let Some(v) = llm.json_schema {
            cfg.llm.json_schema = v;
        }
        if let Some(v) = &llm.notes {
            cfg.llm.notes = Some(v.clone());
        }
    }

    /// Fill in, from the configuration in force, what a settings form leaves
    /// out of the printers it sends. Call it before [`Overlay::apply`] on
    /// anything that came from a page: a key that was not sent is kept, an
    /// empty one is removed, a ceiling curve that was not sent is kept.
    pub fn carry_over(&mut self, current: &Config) {
        if let Some(printers) = &mut self.printers {
            for p in printers {
                let bare = self.clear_curves.contains(&p.name) && p.flow_ceiling_curve.is_empty();
                keep_unsent(p, current.printer(&p.name));
                if bare {
                    p.flow_ceiling_curve.clear();
                }
            }
        }
    }

    /// The dotted paths this document actually sets, for provenance.
    #[must_use]
    pub fn paths(&self) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let v = serde_json::to_value(self).unwrap_or(Value::Null);
        collect(&v, "", &mut out);
        out
    }
}

/// Carry over what a settings form cannot show.
///
/// The printer list is saved as a whole, but the page that edits it is never
/// sent a Moonraker key and has no field for a ceiling curve. Left to plain
/// replacement, pressing Save deleted both from every printer on the list. So:
/// a key that was not sent is kept, an empty one is removed, and a curve that
/// was not sent is kept. A printer is matched by name. Its key is kept only
/// while its address stays the same: a key goes to the address it was saved
/// for, so a printer renamed or moved to another address needs its key typed
/// again. The curve belongs to the hotend, and follows the name.
fn keep_unsent(new: &mut Printer, old: Option<&Printer>) {
    match (new.api_key.as_deref(), new.api_key_env.is_some()) {
        (Some(""), _) => new.api_key = None,
        (None, false) => {
            if let Some(old) = old.filter(|o| crate::same_address(&o.url, &new.url)) {
                new.api_key.clone_from(&old.api_key);
                new.api_key_env.clone_from(&old.api_key_env);
            }
        }
        _ => {}
    }
    if new.flow_ceiling_curve.is_empty() {
        if let Some(old) = old {
            new.flow_ceiling_curve.clone_from(&old.flow_ceiling_curve);
        }
    }
}

/// Where a field's current value came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Source {
    /// The shipped config file.
    File,
    /// A `PRINTLAB_*` environment variable.
    Env,
    /// Saved from the web console.
    Ui,
    /// Nothing set it; this is the built-in default.
    Default,
}

impl Source {
    /// Human wording for the API and the UI.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::File => "config file",
            Self::Env => "environment",
            Self::Ui => "saved in settings",
            Self::Default => "default",
        }
    }
}

/// Which env var would override a given dotted path, if any.
#[must_use]
pub fn env_var_for(path: &str) -> Option<&'static str> {
    Some(match path {
        "llm.base_url" => "PRINTLAB_LLM_BASE_URL",
        "llm.model" => "PRINTLAB_MODEL",
        "llm.api_key" => "PRINTLAB_LLM_API_KEY",
        "llm.samples" => "PRINTLAB_SAMPLES",
        "llm.temperature" => "PRINTLAB_TEMPERATURE",
        "llm.timeout_secs" => "PRINTLAB_TIMEOUT_SECS",
        "llm.json_schema" => "PRINTLAB_LLM_JSON_SCHEMA",
        "llm.send_images" => "PRINTLAB_LLM_IMAGES",
        "llm.notes" => "PRINTLAB_LLM_NOTES",
        "printers" => "PRINTLAB_PRINTERS",
        "web.bind" => "PRINTLAB_BIND",
        "web.record_path" => "PRINTLAB_RECORD",
        "web.save_images" => "PRINTLAB_SAVE_IMAGES",
        _ => return None,
    })
}

/// Paths the console exposes, and therefore the ones worth reporting provenance
/// for. Everything else stays deployment configuration.
pub const KNOWN_PATHS: &[&str] = &[
    "printers",
    "filaments",
    "llm.base_url",
    "llm.model",
    "llm.api_key",
    "llm.samples",
    "llm.temperature",
    "llm.timeout_secs",
    "llm.send_images",
    "llm.json_schema",
    "llm.notes",
    "web.bind",
    "web.record_path",
];

/// Every dotted path present in a JSON document, skipping `$`-prefixed keys.
fn collect(v: &Value, prefix: &str, out: &mut BTreeSet<String>) {
    match v {
        Value::Object(map) => {
            for (k, val) in map {
                if k.starts_with('$') {
                    continue;
                }
                let path = if prefix.is_empty() {
                    k.clone()
                } else {
                    format!("{prefix}.{k}")
                };
                // Only leaves and arrays are settings; an object is a namespace,
                // and reporting `llm` as "saved in settings" would be noise.
                if !matches!(val, Value::Object(_)) {
                    out.insert(path.clone());
                }
                collect(val, &path, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect(item, prefix, out);
            }
        }
        _ => {}
    }
}

/// The paths a set, non-empty environment variable is currently winning.
///
/// Provenance is "is the variable set", not "did the value move": an env var
/// that happens to equal the file value still wins, and the UI should say so.
fn env_paths_set<G: Fn(&str) -> Option<String>>(get: &G) -> BTreeSet<String> {
    let set = |var: &str| get(var).map(|v| !v.trim().is_empty()).unwrap_or(false);
    KNOWN_PATHS
        .iter()
        .copied()
        .filter(|path| {
            let path = *path;
            match env_var_for(path) {
                Some(var) => set(var) || (path == "web.bind" && set("PORT")),
                None => false,
            }
        })
        .map(|p| (*p).to_string())
        .collect()
}

/// The live configuration plus the layers under it and the overlay on top.
///
/// The web service holds this behind a lock: saving swaps the config and rebuilds
/// the model client, while an in-flight diagnosis keeps the snapshot it started
/// with.
pub struct Registry {
    /// The effective config: file + env + overlay.
    pub config: Config,
    /// Where the overlay is written.
    pub overlay_path: PathBuf,
    /// The config file that was read, if any.
    pub file_path: Option<PathBuf>,
    file_paths: BTreeSet<String>,
    env_paths: BTreeSet<String>,
    ui_paths: BTreeSet<String>,
    overlay: Overlay,
    /// The environment as observed at load, so `reset` rebuilds from the same
    /// values it did and does not depend on a later `set_var` anywhere.
    env: Vec<(String, String)>,
}

fn snapshot_env<G: Fn(&str) -> Option<String>>(get: &G) -> Vec<(String, String)> {
    let mut vars: Vec<&str> = KNOWN_PATHS
        .iter()
        .copied()
        .filter_map(env_var_for)
        .collect();
    vars.push("PORT");
    let mut out = Vec::new();
    for var in vars {
        if let Some(v) = get(var).filter(|v| !v.trim().is_empty()) {
            out.push((var.to_string(), v));
        }
    }
    out
}

impl Registry {
    /// Read the config file (optional), the environment, and the overlay.
    ///
    /// A corrupt overlay must not brick a working deployment: it is reported on
    /// stderr and ignored, leaving file + env in force.
    pub fn load<G: Fn(&str) -> Option<String>>(
        file: Option<&Path>,
        overlay_path: &Path,
        get: G,
    ) -> Result<Self, Error> {
        let file_paths = match file.filter(|p| p.exists()) {
            Some(p) => {
                let mut paths = BTreeSet::new();
                if let Ok(text) = std::fs::read_to_string(p) {
                    if let Ok(v) = serde_json::from_str::<Value>(&text) {
                        collect(&v, "", &mut paths);
                    }
                }
                paths
            }
            None => BTreeSet::new(),
        };
        let env_paths = env_paths_set(&get);
        let env = snapshot_env(&get);
        let lookup = |k: &str| {
            env.iter()
                .find(|(name, _)| name == k)
                .map(|(_, v)| v.clone())
        };

        let mut config = match file.filter(|p| p.exists()) {
            Some(p) => Config::load(p)?,
            None => Config::from_env_with(&get)?,
        };
        // Idempotent when `Config::load` already applied it; required when the
        // config came from the environment alone.
        config.overlay_env(lookup)?;

        let mut overlay = Overlay::default();
        let mut ui_paths = BTreeSet::new();
        if overlay_path.exists() {
            match std::fs::read_to_string(overlay_path)
                .map_err(|e| Error::Invalid(format!("read {}: {e}", overlay_path.display())))
                .and_then(|text| {
                    serde_json::from_str::<Overlay>(&text).map_err(|e| {
                        Error::Invalid(format!("parse {}: {e}", overlay_path.display()))
                    })
                }) {
                Ok(o) => {
                    ui_paths = o.paths();
                    o.apply(&mut config);
                    overlay = o;
                }
                Err(e) => {
                    eprintln!("warning: ignoring the saved settings overlay — {e}");
                }
            }
        }
        config.validate()?;
        Ok(Self {
            config,
            overlay_path: overlay_path.to_path_buf(),
            file_path: file.map(PathBuf::from),
            file_paths,
            env_paths,
            ui_paths,
            overlay,
            env,
        })
    }

    /// A registry over a config built in memory, with nothing on disk. For tests
    /// and for `--no-llm` style paths where saving is not meaningful: provenance
    /// reports every field as a default, and `save` still writes the overlay if
    /// asked.
    #[must_use]
    pub fn in_memory(config: Config) -> Self {
        Self::in_memory_at(config, Self::default_overlay_path())
    }

    /// [`Registry::in_memory`] with the overlay written somewhere specific, for
    /// tests and for `--settings PATH`.
    #[must_use]
    pub fn in_memory_at(config: Config, overlay_path: PathBuf) -> Self {
        Self {
            config,
            overlay_path,
            file_path: None,
            file_paths: BTreeSet::new(),
            env_paths: BTreeSet::new(),
            ui_paths: BTreeSet::new(),
            overlay: Overlay::default(),
            env: Vec::new(),
        }
    }

    /// The default overlay location.
    #[must_use]
    pub fn default_overlay_path() -> PathBuf {
        std::env::var("PRINTLAB_SETTINGS")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("data/settings.json"))
    }

    /// Where a dotted path's value came from right now.
    #[must_use]
    pub fn source(&self, path: &str) -> Source {
        if self.ui_paths.contains(path) {
            Source::Ui
        } else if self.env_paths.contains(path) {
            Source::Env
        } else if self.file_paths.contains(path) {
            Source::File
        } else {
            Source::Default
        }
    }

    /// The overlay as saved, with the API key replaced by a boolean.
    #[must_use]
    pub fn overlay_redacted(&self) -> Value {
        let mut v = serde_json::to_value(&self.overlay).unwrap_or(Value::Null);
        if let Some(llm) = v.get_mut("llm").and_then(Value::as_object_mut) {
            let set = llm
                .get("api_key")
                .map(|k| !k.is_null() && !k.as_str().is_some_and(|s| s.is_empty()))
                .unwrap_or(false);
            llm.remove("api_key");
            llm.insert("api_key_set".into(), Value::Bool(set));
        }
        v
    }

    /// Whether anything at all has been saved from the console.
    #[must_use]
    pub fn has_saved(&self) -> bool {
        !self.ui_paths.is_empty()
    }

    /// Whether the effective config currently carries a key at all, however it
    /// got there (file, env, or overlay).
    #[must_use]
    pub fn has_api_key(&self) -> bool {
        self.config.llm.api_key.is_some()
    }

    /// Merge a patch into the overlay, validate the result, then write it.
    ///
    /// Temp file plus rename: a crash mid-write must not leave a truncated
    /// settings file that fails to parse on the next boot. A rejected save
    /// leaves the running configuration exactly as it was.
    pub fn save(&mut self, mut patch: Overlay) -> Result<(), Error> {
        patch.carry_over(&self.config);
        let mut merged = self.overlay.clone();
        if patch.printers.is_some() {
            merged.printers = patch.printers;
        }
        if patch.filaments.is_some() {
            merged.filaments = patch.filaments;
        }
        if let Some(llm) = patch.llm {
            let cur = merged.llm.get_or_insert_with(LlmPatch::default);
            let LlmPatch {
                base_url,
                model,
                api_key,
                samples,
                temperature,
                max_output_tokens,
                timeout_secs,
                send_images,
                json_schema,
                notes,
            } = llm;
            if base_url.is_some() {
                cur.base_url = base_url;
            }
            if model.is_some() {
                cur.model = model;
            }
            if api_key.is_some() {
                cur.api_key = api_key;
            }
            if samples.is_some() {
                cur.samples = samples;
            }
            if temperature.is_some() {
                cur.temperature = temperature;
            }
            if max_output_tokens.is_some() {
                cur.max_output_tokens = max_output_tokens;
            }
            if timeout_secs.is_some() {
                cur.timeout_secs = timeout_secs;
            }
            if send_images.is_some() {
                cur.send_images = send_images;
            }
            if json_schema.is_some() {
                cur.json_schema = json_schema;
            }
            if notes.is_some() {
                cur.notes = notes;
            }
        }
        merged.comment = Some(Overlay::NOTE.to_string());

        let mut trial = self.config.clone();
        merged.apply(&mut trial);
        trial.validate()?;

        let text = serde_json::to_string_pretty(&merged)
            .map_err(|e| Error::Invalid(format!("serialize settings: {e}")))?;
        if let Some(parent) = self.overlay_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent).map_err(|source| Error::Io {
                    path: parent.display().to_string(),
                    source,
                })?;
            }
        }
        let tmp = self.overlay_path.with_file_name(format!(
            "{}.tmp",
            self.overlay_path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "settings.json".into())
        ));
        std::fs::write(&tmp, &text).map_err(|source| Error::Io {
            path: tmp.display().to_string(),
            source,
        })?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // This file may hold an API key: owner read/write only.
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, &self.overlay_path).map_err(|source| Error::Io {
            path: self.overlay_path.display().to_string(),
            source,
        })?;

        self.ui_paths = merged.paths();
        self.overlay = merged;
        self.config = trial;
        Ok(())
    }

    /// Delete the overlay and fall back to the layers below.
    pub fn reset(&mut self) -> Result<(), Error> {
        if self.overlay_path.exists() {
            std::fs::remove_file(&self.overlay_path).map_err(|source| Error::Io {
                path: self.overlay_path.display().to_string(),
                source,
            })?;
        }
        self.overlay = Overlay::default();
        self.ui_paths.clear();
        let lookup = |k: &str| {
            self.env
                .iter()
                .find(|(name, _)| name == k)
                .map(|(_, v)| v.clone())
        };
        let mut config = match self.file_path.as_deref().filter(|p| p.exists()) {
            Some(p) => Config::load(p)?,
            None => Config::from_env_with(lookup)?,
        };
        config.overlay_env(lookup)?;
        config.validate()?;
        self.config = config;
        Ok(())
    }

    /// Provenance for everything the console shows.
    #[must_use]
    pub fn provenance(&self) -> Value {
        let mut map = serde_json::Map::new();
        for path in KNOWN_PATHS {
            map.insert(
                (*path).to_string(),
                Value::String(self.source(path).as_str().to_string()),
            );
        }
        Value::Object(map)
    }

    /// Where the overlay lives, for the UI's warning line.
    #[must_use]
    pub fn overlay_display(&self) -> String {
        self.overlay_path.display().to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Llm, Web};
    use serde_json::json;

    fn base() -> Config {
        Config::from_json(
            r#"{
                "printers":[{"name":"voron","url":"http://10.0.0.5:7125"}],
                "llm":{"base_url":"http://file:8000/v1","model":"from-file","api_key":"sk-file"}
            }"#,
            "test",
        )
        .unwrap()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pl-settings-{}-{name}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir.join("settings.json")
    }

    /// A registry with no file on disk, driven purely by the environment.
    fn env_registry(path: &Path) -> Registry {
        Registry::load(None, path, |k| match k {
            "PRINTLAB_PRINTERS" => Some("a=http://10.0.0.1".into()),
            "PRINTLAB_LLM_BASE_URL" => Some("http://l/v1".into()),
            "PRINTLAB_MODEL" => Some("env-model".into()),
            _ => None,
        })
        .unwrap()
    }

    #[test]
    fn a_patch_leaves_untouched_fields_alone() {
        let mut cfg = base();
        Overlay {
            llm: Some(LlmPatch {
                model: Some("from-ui".into()),
                ..Default::default()
            }),
            ..Default::default()
        }
        .apply(&mut cfg);
        assert_eq!(cfg.llm.model, "from-ui");
        assert_eq!(
            cfg.llm.base_url, "http://file:8000/v1",
            "not sent, not changed"
        );
        assert_eq!(cfg.llm.api_key.as_deref(), Some("sk-file"));
        assert_eq!(cfg.printers.len(), 1);
    }

    #[test]
    fn the_api_key_has_three_meanings() {
        let mut cfg = base();
        Overlay {
            llm: Some(LlmPatch {
                api_key: Some(String::new()),
                ..Default::default()
            }),
            ..Default::default()
        }
        .apply(&mut cfg);
        assert_eq!(cfg.llm.api_key, None, "empty string clears");

        // The console sets a literal key or clears it; `api_key_env` is a
        // file/env-only mechanism, and an explicit key must replace any
        // reference left over from it.
        let mut cfg2 = base();
        cfg2.llm.api_key_env = Some("leftover".into());
        Overlay {
            llm: Some(LlmPatch {
                api_key: Some("sk-new".into()),
                ..Default::default()
            }),
            ..Default::default()
        }
        .apply(&mut cfg2);
        assert_eq!(cfg2.llm.api_key.as_deref(), Some("sk-new"));
        assert_eq!(
            cfg2.llm.api_key_env, None,
            "an explicit key beats a reference"
        );
    }

    #[test]
    fn replacing_the_fleet_replaces_all_of_it() {
        let mut cfg = base();
        let replacement = Printer {
            name: "mini".into(),
            url: "http://10.0.0.6".into(),
            ..cfg.printers[0].clone()
        };
        Overlay {
            printers: Some(vec![replacement]),
            ..Default::default()
        }
        .apply(&mut cfg);
        assert_eq!(cfg.printers.len(), 1);
        assert_eq!(cfg.printers[0].name, "mini");
    }

    #[test]
    fn the_saved_overlay_beats_the_file_and_the_environment() {
        let dir = scratch("precedence");
        let path = &dir;
        let cfg_file = path.with_file_name("printlab.json");
        std::fs::write(
            &cfg_file,
            r#"{"printers":[{"name":"a","url":"http://a:7125"}],
                "llm":{"base_url":"http://file/v1","model":"file-model"}}"#,
        )
        .unwrap();
        std::fs::write(
            path,
            serde_json::to_string(&Overlay {
                llm: Some(LlmPatch {
                    model: Some("ui-model".into()),
                    ..Default::default()
                }),
                ..Default::default()
            })
            .unwrap(),
        )
        .unwrap();

        let reg = Registry::load(Some(&cfg_file), path, |k| match k {
            "PRINTLAB_MODEL" => Some("env-model".into()),
            _ => None,
        })
        .unwrap();
        assert_eq!(reg.config.llm.model, "ui-model", "the console wins");
        assert_eq!(reg.config.llm.base_url, "http://file/v1");
        assert_eq!(reg.source("llm.model"), Source::Ui);
        assert_eq!(reg.source("llm.base_url"), Source::File);
        assert_eq!(reg.source("llm.samples"), Source::Default);
        assert_eq!(reg.source("printers"), Source::File);
        assert_eq!(reg.source("llm.temperature"), Source::Default);
    }

    #[test]
    fn provenance_names_the_env_var_that_is_actually_setting_it() {
        let path = scratch("env-prov");
        let reg = env_registry(&path);
        assert_eq!(reg.source("printers"), Source::Env);
        assert_eq!(reg.source("llm.model"), Source::Env);
        assert_eq!(reg.source("llm.samples"), Source::Default);
        assert_eq!(
            env_var_for("llm.model"),
            Some("PRINTLAB_MODEL"),
            "so the UI can say what to unset"
        );
        assert_eq!(env_var_for("llm.max_output_tokens"), None);
    }

    #[test]
    fn an_env_var_equal_to_the_file_still_counts_as_env() {
        let path = scratch("same-value");
        let cfg_file = path.with_file_name("printlab.json");
        std::fs::write(
            &cfg_file,
            r#"{"printers":[{"name":"a","url":"http://a:7125"}],
                "llm":{"base_url":"http://l/v1","model":"same"}}"#,
        )
        .unwrap();
        let reg = Registry::load(Some(&cfg_file), &path, |k| {
            (k == "PRINTLAB_MODEL").then(|| "same".to_string())
        })
        .unwrap();
        assert_eq!(reg.config.llm.model, "same");
        assert_eq!(reg.source("llm.model"), Source::Env, "wins, even at parity");
    }

    #[test]
    fn saving_validates_then_writes_and_survives_a_restart() {
        let path = scratch("save");
        let mut reg = env_registry(&path);

        let bad = Overlay {
            llm: Some(LlmPatch {
                base_url: Some("not a url".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert!(reg.save(bad).is_err(), "a bad endpoint is refused");
        assert_eq!(
            reg.config.llm.base_url, "http://l/v1",
            "unchanged on rejection"
        );
        assert!(!path.exists(), "nothing written on rejection");

        reg.save(Overlay {
            llm: Some(LlmPatch {
                model: Some("qwen-vl".into()),
                api_key: Some("sk-ui".into()),
                samples: Some(5),
                ..Default::default()
            }),
            ..Default::default()
        })
        .expect("good save");
        assert_eq!(reg.config.llm.model, "qwen-vl");
        assert_eq!(reg.config.llm.samples, 5);

        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(on_disk.contains("sk-ui"), "the key is stored to be reused");
        assert!(on_disk.contains("$comment"), "and the file says what it is");

        let reloaded =
            Registry::load(None, &path, |_| None).expect("a service with no fleet still boots");
        // No printers and no endpoint from the environment this time: the overlay
        // carries them only if they were saved. Starting anyway is the point —
        // that is a fresh container waiting for its operator to open the console —
        // but it must report itself as unusable rather than a service that can
        // answer.
        assert!(!reloaded.config.ready());
        assert_eq!(reloaded.config.unconfigured().len(), 2);
        assert!(reloaded.config.validate().is_ok());

        let reloaded = env_registry(&path);
        assert_eq!(reloaded.config.llm.model, "qwen-vl", "survives a restart");
        assert_eq!(reloaded.config.llm.api_key.as_deref(), Some("sk-ui"));

        // A second partial save does not lose the first.
        let mut reg2 = reloaded;
        reg2.save(Overlay {
            llm: Some(LlmPatch {
                samples: Some(2),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(reg2.config.llm.model, "qwen-vl", "still there");
        assert_eq!(reg2.config.llm.api_key.as_deref(), Some("sk-ui"));
        assert_eq!(reg2.config.llm.samples, 2);
    }

    #[test]
    fn the_key_is_never_echoed_back() {
        let path = scratch("redact");
        let mut reg = env_registry(&path);
        reg.save(Overlay {
            llm: Some(LlmPatch {
                base_url: Some("http://x/v1".into()),
                model: Some("x".into()),
                api_key: Some("sk-super-secret".into()),
                ..Default::default()
            }),
            printers: Some(vec![Printer {
                name: "p".into(),
                url: "http://p:7125".into(),
                ..base().printers[0].clone()
            }]),
            ..Default::default()
        })
        .unwrap();
        let shown = reg.overlay_redacted().to_string();
        assert!(!shown.contains("super-secret"), "{shown}");
        assert!(shown.contains("api_key_set"), "{shown}");
        assert!(reg.has_api_key());
        assert!(!reg.config.redacted().to_string().contains("super-secret"));
    }

    #[test]
    fn clearing_the_key_reports_it_as_absent_afterwards() {
        let path = scratch("clear");
        let mut reg = env_registry(&path);
        reg.save(Overlay {
            llm: Some(LlmPatch {
                api_key: Some("sk-first".into()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert!(reg.has_api_key());
        reg.save(Overlay {
            llm: Some(LlmPatch {
                api_key: Some(String::new()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert!(!reg.has_api_key());
        assert_eq!(
            reg.overlay_redacted()["llm"]["api_key_set"],
            false,
            "the UI must show 'no key', not 'unchanged'"
        );
    }

    #[test]
    fn saving_the_printer_list_keeps_what_the_form_cannot_show() {
        let path = scratch("keep");
        let mut reg = env_registry(&path);
        let with_secrets = Printer {
            api_key: Some("moon-secret".into()),
            flow_ceiling_curve: vec![[220.0, 12.0], [260.0, 21.0]],
            filament_diameter_mm: 2.85,
            ..reg.config.printers[0].clone()
        };
        reg.save(Overlay {
            printers: Some(vec![with_secrets.clone()]),
            ..Default::default()
        })
        .unwrap();

        // What the page sends back: the fields it has, and no key or curve.
        let from_form = Printer {
            label: Some("Renamed on the page".into()),
            api_key: None,
            flow_ceiling_curve: vec![],
            ..with_secrets.clone()
        };
        reg.save(Overlay {
            printers: Some(vec![from_form.clone()]),
            ..Default::default()
        })
        .unwrap();
        let kept = &reg.config.printers[0];
        assert_eq!(kept.label.as_deref(), Some("Renamed on the page"));
        assert_eq!(
            kept.api_key.as_deref(),
            Some("moon-secret"),
            "not sent, kept"
        );
        assert_eq!(kept.flow_ceiling_curve.len(), 2, "not sent, kept");
        // Said out loud, the curve goes, and the instruction is not stored.
        let mut gone = reg.config.printers[0].clone();
        gone.flow_ceiling_curve.clear();
        let mut clear = Overlay {
            printers: Some(vec![gone]),
            clear_curves: vec![reg.config.printers[0].name.clone()],
            ..Overlay::default()
        };
        assert!(!serde_json::to_string(&clear)
            .unwrap()
            .contains("clear_curves"));
        clear.carry_over(&reg.config);
        assert!(clear.printers.unwrap()[0].flow_ceiling_curve.is_empty());
        assert_eq!(kept.filament_diameter_mm, 2.85);

        // An empty key is the way to remove one, and a typed one replaces it.
        reg.save(Overlay {
            printers: Some(vec![Printer {
                api_key: Some(String::new()),
                ..from_form.clone()
            }]),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(reg.config.printers[0].api_key, None, "empty removes");
        reg.save(Overlay {
            printers: Some(vec![Printer {
                api_key: Some("typed".into()),
                ..from_form.clone()
            }]),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(reg.config.printers[0].api_key.as_deref(), Some("typed"));

        // The same printer at another address: the key stays behind, the
        // curve comes along.
        reg.save(Overlay {
            printers: Some(vec![Printer {
                url: "http://10.0.0.99:7125".into(),
                api_key: None,
                ..from_form.clone()
            }]),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            reg.config.printers[0].api_key, None,
            "a key is not sent to an address it was not saved for"
        );
        assert_eq!(reg.config.printers[0].flow_ceiling_curve.len(), 2);

        // A printer under a new name is a new printer: nothing to carry over.
        reg.save(Overlay {
            printers: Some(vec![Printer {
                name: "other".into(),
                api_key: None,
                ..from_form
            }]),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(reg.config.printers[0].api_key, None);
    }

    #[test]
    fn a_corrupt_overlay_is_ignored_rather_than_fatal() {
        let path = scratch("corrupt");
        std::fs::write(&path, "{ this is not json").unwrap();
        let reg = env_registry_hard(&path);
        assert_eq!(reg.config.llm.model, "env-model", "env still applies");
        assert_eq!(
            reg.overlay,
            Overlay::default(),
            "the bad file is not trusted"
        );
        assert!(reg.ui_paths.is_empty());
    }

    fn env_registry_hard(path: &Path) -> Registry {
        Registry::load(None, path, |k| match k {
            "PRINTLAB_PRINTERS" => Some("a=http://10.0.0.1".into()),
            "PRINTLAB_LLM_BASE_URL" => Some("http://l/v1".into()),
            "PRINTLAB_MODEL" => Some("env-model".into()),
            _ => None,
        })
        .unwrap()
    }

    #[test]
    fn reset_falls_back_to_the_layers_below() {
        let path = scratch("reset");
        let mut reg = env_registry_hard(&path);
        reg.save(Overlay {
            llm: Some(LlmPatch {
                model: Some("ui-model".into()),
                ..Default::default()
            }),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(reg.config.llm.model, "ui-model");
        reg.reset().unwrap();
        assert_eq!(reg.config.llm.model, "env-model", "back to the environment");
        assert!(!path.exists());
        assert_eq!(reg.source("llm.model"), Source::Env);
    }

    #[test]
    fn provenance_covers_everything_the_console_shows() {
        let path = scratch("prov");
        let reg = env_registry_hard(&path);
        let prov = reg.provenance();
        for path in KNOWN_PATHS {
            assert!(
                prov.get(*path).is_some(),
                "{path} has no provenance in {prov}"
            );
        }
        assert_eq!(prov["llm.base_url"], "environment");
    }

    #[test]
    fn the_patch_type_round_trips_through_json() {
        let text = json!({"model": "m", "samples": 4}).to_string();
        let parsed: LlmPatch = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed.model.as_deref(), Some("m"));
        assert_eq!(parsed.samples, Some(4));
        assert!(parsed.api_key.is_none(), "absent, not empty");
        let full = Overlay {
            llm: Some(parsed),
            ..Overlay::default()
        };
        assert_eq!(
            full.paths().into_iter().collect::<Vec<_>>().join(","),
            "llm.model,llm.samples"
        );
        // A `$comment` key is documentation, not a field, and must not break the
        // overlay the way it does not break the main config.
        let with_comment = json!({"$comment": "hi", "llm": {"model": "m"}});
        let parsed: Overlay = serde_json::from_value(with_comment).unwrap();
        assert_eq!(parsed.llm.unwrap().model.as_deref(), Some("m"));
    }

    #[test]
    fn an_empty_overlay_changes_nothing_at_all() {
        // Guards against the overlay inventing defaults the console never shows:
        // saving one field must not silently reset another.
        let cfg = Config {
            printers: base().printers,
            filaments: vec![],
            llm: Llm {
                base_url: "http://l/v1".into(),
                model: "m".into(),
                api_key: None,
                api_key_env: None,
                temperature: 0.6,
                samples: 3,
                max_output_tokens: 2000,
                timeout_secs: 180,
                json_schema: true,
                send_images: true,
                notes: None,
            },
            web: Web::default(),
            flow_ceiling_mm3_s: 14.0,
        };
        let mut same = cfg.clone();
        Overlay::default().apply(&mut same);
        assert_eq!(cfg, same);
    }

    #[test]
    fn the_overlay_path_is_env_configurable_for_containers() {
        // `/app/data` is the mounted volume; the default is repo-relative.
        assert!(Registry::default_overlay_path().ends_with("settings.json"));
    }
}
