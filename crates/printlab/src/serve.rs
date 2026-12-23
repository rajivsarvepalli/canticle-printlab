//! `printlab serve` and `printlab doctor` — run the website, and prove the
//! wiring without rendering a page.
//!
//! Both take the same config resolution, so what `doctor` reports is exactly
//! what `serve` will use: same file, same environment overrides, same secrets.

use crate::{flag, outln};
use pl_config::{Config, Registry};
use pl_web::{App, Backend as _, Live};
use std::io::Read;

/// Where the config comes from: `--config PATH`, else `$PRINTLAB_CONFIG`,
/// else `./config/printlab.json`, else `~/.config/printlab/printlab.json`,
/// else the environment alone.
///
/// The order matters for containers: a mounted file wins over defaults, and an
/// environment override wins over both (`pl_config::Config::load`).
pub fn config_from_args(args: &[String]) -> Result<Config, String> {
    if let Some(path) = flag(args, "--config") {
        if path == "-" {
            let mut text = String::new();
            std::io::stdin()
                .read_to_string(&mut text)
                .map_err(|e| format!("read stdin: {e}"))?;
            let mut cfg = Config::from_json(&text, "<stdin>").map_err(|e| e.to_string())?;
            cfg.overlay_env(|k| std::env::var(k).ok())
                .and_then(|()| cfg.resolve_secrets(|k| std::env::var(k).ok()))
                .and_then(|()| cfg.validate())
                .map_err(|e| e.to_string())?;
            return Ok(cfg);
        }
        return Config::load(std::path::Path::new(&path)).map_err(|e| e.to_string());
    }
    let candidates = config_candidates();
    if let Some(path) = candidates.iter().find(|p| p.exists()) {
        eprintln!("config: {}", path.display());
        return Config::load(path).map_err(|e| e.to_string());
    }
    eprintln!(
        "config: none of {} found; using the environment",
        candidates
            .iter()
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>()
            .join(", ")
    );
    Config::from_env().map_err(|e| e.to_string())
}

/// Where a config file may live, in the order it is tried.
fn config_candidates() -> Vec<std::path::PathBuf> {
    env_config_path(&|k| std::env::var(k).ok())
        .into_iter()
        .chain(
            ["config/printlab.json", "printlab.json"]
                .iter()
                .map(std::path::PathBuf::from),
        )
        .chain(
            std::env::var("HOME")
                .ok()
                .map(|h| std::path::PathBuf::from(h).join(".config/printlab/printlab.json")),
        )
        .collect()
}

/// `$PRINTLAB_CONFIG` as a path, when it names one.
///
/// Blank counts as unset: a compose file sets its variables unconditionally, and
/// `PRINTLAB_CONFIG=` in `.env` means "not here", not "the empty path".
fn env_config_path(get: &dyn Fn(&str) -> Option<String>) -> Option<std::path::PathBuf> {
    get("PRINTLAB_CONFIG")
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
}

/// The config file to read: `--config PATH`, then `$PRINTLAB_CONFIG`, then the
/// usual places. `Some` even when the path does not exist, so `Registry` can
/// report provenance against the file it was pointed at.
fn config_path(args: &[String]) -> Result<Option<std::path::PathBuf>, String> {
    if let Some(path) = flag(args, "--config") {
        if path == "-" {
            return Ok(None);
        }
        let p = std::path::PathBuf::from(&path);
        // An explicit `--config` that does not exist is an error, not a hint:
        // silently falling back to the environment is how a typo'd mount in a
        // compose file becomes "why is it talking to the wrong printer".
        if !p.exists() {
            return Err(format!("no config file at {}", p.display()));
        }
        return Ok(Some(p));
    }
    // A named file that is not there is usually a mount that did not happen. Not
    // fatal — the environment may be a complete config on its own — but said out
    // loud, because the quiet version is a container talking to the wrong fleet.
    if let Some(explicit) = env_config_path(&|k| std::env::var(k).ok()) {
        if !explicit.exists() {
            eprintln!(
                "warning: PRINTLAB_CONFIG={} is not there; falling back to the other places and the environment",
                explicit.display()
            );
        }
    }
    Ok(config_candidates().into_iter().find(|p| p.exists()))
}

/// The config file plus the console's overlay, resolved the same way for every
/// command that can change them.
fn registry_from_args(args: &[String]) -> Result<Registry, String> {
    let file = config_path(args)?;
    let overlay = std::env::var("PRINTLAB_SETTINGS")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("data/settings.json"));
    if let Some(p) = &file {
        eprintln!("config: {}", p.display());
    }
    eprintln!(
        "saved settings (from the web console): {}",
        if overlay.exists() {
            overlay.display().to_string()
        } else {
            format!("{} (none yet)", overlay.display())
        }
    );
    Registry::load(file.as_deref(), &overlay, |k| std::env::var(k).ok()).map_err(|e| e.to_string())
}

/// A directory to serve the page from instead of the copy in the binary:
/// `--static DIR`, else `$PRINTLAB_STATIC_DIR`. For working on the page.
fn static_dir(args: &[String]) -> Option<String> {
    flag(args, "--static").or_else(|| {
        std::env::var("PRINTLAB_STATIC_DIR")
            .ok()
            .filter(|v| !v.trim().is_empty())
    })
}

fn with_static<B: pl_web::Backend>(app: App<B>, dir: Option<String>) -> App<B> {
    match dir {
        Some(dir) => {
            outln!("  note: serving the page from {dir}, read afresh on every request");
            app.with_static_dir(dir)
        }
        None => app,
    }
}

/// `printlab serve --demo`: the page against a built-in printer and a scripted
/// model. No config is read, no network is touched and nothing is written.
fn demo_cmd(args: &[String]) -> Result<(), String> {
    let bind = flag(args, "--bind")
        .or_else(|| std::env::var("PRINTLAB_BIND").ok())
        .unwrap_or_else(|| "127.0.0.1:8130".into());
    let pause_ms = std::env::var("PRINTLAB_DEMO_PAUSE_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(1400);
    init_tracing();
    outln!("  printlab demo on http://{bind} (Ctrl-C to stop)");
    outln!("  a built-in printer and a scripted model: nothing here is real,");
    outln!("  nothing is sent anywhere and nothing is written to disk");
    if bind.starts_with("127.") || bind.starts_with("localhost") {
        outln!("  to open it from a phone on this network: --bind 0.0.0.0:8130");
    }
    let dir = static_dir(args);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    runtime
        .block_on(async {
            let demo = pl_web::demo::Demo::new(std::time::Duration::from_millis(pause_ms));
            let app = with_static(App::new(demo), dir);
            pl_web::serve_at(app, &bind).await
        })
        .map_err(|e| format!("bind {bind}: {e}"))
}

/// Whether only this computer can reach an address.
fn on_loopback(bind: &str) -> bool {
    ["127.", "localhost", "[::1]"]
        .iter()
        .any(|own| bind.starts_with(own))
}

/// `printlab reports export`: every kept report as JSON Lines, oldest first,
/// for `grep`, for diffs and for whatever read the old record file.
pub fn reports_cmd(args: &[String]) -> Result<(), String> {
    if args.first().map(String::as_str) != Some("export") {
        return Err("usage: printlab reports export [--record PATH] [--out FILE]".into());
    }
    let record = match flag(args, "--record") {
        Some(path) => path,
        None => registry_from_args(args)?
            .config
            .web
            .record_path
            .ok_or("recording is off, so there is nothing to export")?,
    };
    let path = pl_diagnose::store::store_path(std::path::Path::new(&record));
    if !path.is_file() {
        return Err(format!("no reports at {}", path.display()));
    }
    let store = pl_diagnose::store::Store::open_existing(&path).map_err(|e| e.to_string())?;
    let n = match flag(args, "--out") {
        Some(out) => {
            let mut f = std::io::BufWriter::new(
                std::fs::File::create(&out).map_err(|e| format!("write {out}: {e}"))?,
            );
            let n = store.export(&mut f).map_err(|e| e.to_string())?;
            std::io::Write::flush(&mut f).map_err(|e| format!("write {out}: {e}"))?;
            n
        }
        None => store
            .export(&mut std::io::stdout().lock())
            .map_err(|e| e.to_string())?,
    };
    eprintln!("{n} report(s)");
    Ok(())
}

/// Bind the web service and serve until interrupted.
pub fn serve_cmd(args: &[String]) -> Result<(), String> {
    if args.iter().any(|a| a == "--demo") {
        return demo_cmd(args);
    }
    let mut reg = registry_from_args(args)?;
    let mut cfg = reg.config.clone();
    if let Some(bind) = flag(args, "--bind") {
        cfg.web.bind = bind;
    }
    if let Some(model) = flag(args, "--model") {
        cfg.llm.model = model;
    }
    cfg.validate().map_err(|e| e.to_string())?;
    reg.config = cfg.clone();
    init_tracing();
    // Log the resolved config on startup, because "which printer was that
    // again?" should never require reading a file inside a container.
    outln!("{cfg}");
    outln!();
    outln!(
        "  printlab serving on http://{} (Ctrl-C to stop)",
        cfg.web.bind
    );
    outln!(
        "  {} printer(s), model {} via {}",
        cfg.printers.len(),
        cfg.llm.model,
        cfg.llm.responses_url()
    );
    if cfg.llm.api_key.is_none() {
        outln!("  note: no llm api key configured (fine for llama.cpp, not for a gateway)");
    }
    // Booting unconfigured is supported — the console is how you finish the
    // setup — but it has to be loud, or the first thing the operator learns is
    // that a diagnosis 412s for a reason nobody mentioned.
    for missing in cfg.unconfigured() {
        outln!("  note: {missing}");
    }
    if !on_loopback(&cfg.web.bind) {
        outln!(
            "  note: there is no sign-in. Anyone who can reach this address can start the prints you allow, change settings and delete reports"
        );
    }
    if reg.has_saved() {
        outln!(
            "  note: settings saved from the console override the file and the environment ({}); clear them in Settings",
            reg.overlay_display()
        );
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    let dir = static_dir(args);
    runtime
        .block_on(async {
            let live = Live::new(reg);
            // Now, and not at the first request: an old record is read in
            // here, and a folder that cannot be written is said here.
            if let Err(e) = live.open_reports() {
                eprintln!("warning: reports cannot be kept: {e}");
            }
            let app = with_static(App::new(live), dir);
            if let Err(e) = pl_web::serve(app).await {
                eprintln!("error: bind {}: {e}", cfg.web.bind);
                return Err(());
            }
            Ok(())
        })
        .map_err(|()| "serve failed".to_string())
}

/// Ask every printer and the model endpoint what they think of each other.
pub fn doctor_cmd(args: &[String]) -> Result<(), String> {
    let reg = registry_from_args(args)?;
    let cfg = reg.config.clone();
    let provenance = reg.provenance();
    init_tracing();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    runtime.block_on(async move {
        outln!("{cfg}");
        outln!();
        // Where each non-default value came from. In a container this is the
        // answer to "I edited the compose file and nothing happened": settings
        // saved from the console win over both, and this says so explicitly.
        let shown: Vec<String> = provenance
            .as_object()
            .into_iter()
            .flat_map(|m| m.iter())
            .filter(|(_, v)| v.as_str() != Some("default"))
            .map(|(k, v)| format!("{k}={}", v.as_str().unwrap_or("?")))
            .collect();
        if !shown.is_empty() {
            outln!("  sources: {}", shown.join(", "));
            outln!();
        }
        let live = Live::new(reg);
        let mut bad = 0usize;
        for p in &cfg.printers {
            let h = live
                .health_one(&p.name)
                .await
                .unwrap_or_else(|e| pl_printers::Health {
                    name: p.name.clone(),
                    label: p.display().to_string(),
                    moonraker: false,
                    klippy_state: "unknown".into(),
                    failed_components: vec![],
                    state_message: None,
                    problem: Some(e.to_string()),
                });
            let mark = if h.ok() { "ok  " } else { "FAIL" };
            if !h.ok() {
                bad += 1;
            }
            outln!(
                "  [{mark}] {:<16} {} {}{}",
                p.name,
                h.klippy_state,
                h.label,
                h.problem.map(|m| format!(" — {m}")).unwrap_or_default()
            );
        }
        // The model probe is a `GET /models`: free, and it separates "wrong URL"
        // from "server up but the model id is wrong", which is the failure that
        // costs a whole diagnosis to discover otherwise.
        match live.probe_llm().await {
            Ok(models) => {
                let ids: Vec<String> = models
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|m| m.get("id").and_then(serde_json::Value::as_str))
                            .map(str::to_string)
                            .take(12)
                            .collect()
                    })
                    .unwrap_or_default();
                let have = pl_llm::offers(&ids, &cfg.llm.model);
                outln!(
                    "  [{}] llm {} at {}",
                    if have { "ok  " } else { "WARN" },
                    if have {
                        format!("{:?} is offered", cfg.llm.model)
                    } else {
                        format!("{:?} NOT in the list", cfg.llm.model)
                    },
                    cfg.llm.models_url()
                );
                if !ids.is_empty() {
                    outln!("        offered: {}", ids.join(", "));
                }
                if !have {
                    bad += 1;
                }
            }
            Err(e) => {
                outln!("  [FAIL] llm {}: {e}", cfg.llm.models_url());
                bad += 1;
            }
        }
        outln!();
        outln!(
            "  prompt: {} bytes of instructions, {} catalog settings, {} sample(s)",
            pl_diagnose::instructions(&cfg).len(),
            pl_orca::catalog().len(),
            cfg.llm.samples
        );
        outln!(
            "  limits: {} images, {} MiB each, {} MiB gcode, record {}",
            cfg.web.max_images,
            cfg.web.max_image_bytes / 1048576,
            cfg.web.max_gcode_bytes / 1048576,
            cfg.web.record_path.as_deref().unwrap_or("(off)")
        );
        if bad > 0 {
            Err(format!("{bad} problem(s) found"))
        } else {
            outln!("  everything answers");
            Ok(())
        }
    })
}

/// `printlab ping [URL]` — the container health check.
///
/// It asks the listening socket rather than looking for the process, because
/// "bound but wedged" is the failure mode worth catching. `curl` is not in the
/// runtime image and this way never needs to be.
pub fn ping_cmd(args: &[String]) -> Result<(), String> {
    let url = args
        .first()
        .cloned()
        .unwrap_or_else(|| "http://127.0.0.1:8130/healthz".into());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    runtime.block_on(async move {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(4))
            .build()
            .map_err(|e| e.to_string())?;
        let started = std::time::Instant::now();
        let resp = client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("{url}: {e}"))?;
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            return Err(format!("{url}: {status}"));
        }
        let parsed: serde_json::Value =
            serde_json::from_str(&body).map_err(|e| format!("{url}: not JSON ({e})"))?;
        if parsed.get("status").and_then(serde_json::Value::as_str) != Some("ok") {
            return Err(format!("{url}: {parsed}"));
        }
        outln!(
            "{url} ok in {} ms ({} printer(s), model {})",
            started.elapsed().as_millis(),
            parsed
                .get("printers")
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(0),
            parsed
                .get("model")
                .and_then(serde_json::Value::as_str)
                .unwrap_or("?"),
        );
        // Alive and ready are different questions, and `printlab ping` is the
        // container healthcheck: a service waiting to be configured from the
        // console must stay up, so this is a note and never a failure.
        if parsed.get("ready").and_then(serde_json::Value::as_bool) == Some(false) {
            let missing: Vec<&str> = parsed
                .get("missing")
                .and_then(serde_json::Value::as_array)
                .map(|a| a.iter().filter_map(serde_json::Value::as_str).collect())
                .unwrap_or_default();
            outln!("  not ready: {}", missing.join("; "));
        }
        Ok(())
    })
}

/// One-line env-filter subscriber, defaulting to `info` unless `RUST_LOG` says
/// otherwise. Container logs should be readable without a restart.
fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new("info,pl_web=info,hyper=warn,rustls=warn"));
    // A second call (a test, or a CLI command run twice) must not panic.
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::env_config_path;
    use std::path::PathBuf;

    /// A stand-in for the process environment, so the decision is tested without
    /// `set_var` (which races every other test in the binary).
    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        move |k| {
            owned
                .iter()
                .find(|(key, _)| key == k)
                .map(|(_, v)| v.clone())
        }
    }

    #[test]
    fn a_blank_env_config_path_means_unset() {
        assert_eq!(env_config_path(&env(&[])), None);
        assert_eq!(env_config_path(&env(&[("PRINTLAB_CONFIG", "")])), None);
        assert_eq!(env_config_path(&env(&[("PRINTLAB_CONFIG", "  ")])), None);
        assert_eq!(
            env_config_path(&env(&[("PRINTLAB_CONFIG", "/config/printlab.json")])),
            Some(PathBuf::from("/config/printlab.json"))
        );
        // Some other variable must not be mistaken for it.
        assert_eq!(env_config_path(&env(&[("PRINTLAB_MODEL", "x")])), None);
    }
}
