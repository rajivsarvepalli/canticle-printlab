//! `printlab diagnose` and `printlab orca` — the same pipeline as the website,
//! from a shell, with no server and no browser.
//!
//! This exists because the moment a loop works, the first thing you want is to
//! run it from a Klipper macro or over ssh. It is also the path the tests use:
//! a diagnosis with no printer and no network is a function call.

use crate::{flag, out, outln, serve::config_from_args};
use pl_config::Config;
use pl_diagnose::{study_with, Ask, Engine, Image};
use pl_llm::ResponsesApi;
use pl_printers::Http;
use std::io::Read;
use std::path::Path;

/// Read a program from a path, `-` (stdin), or a printer.
fn program_from(args: &[String], cfg: &Config) -> Result<Option<String>, String> {
    if let Some(path) = flag(args, "--gcode") {
        if path == "-" {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .map_err(|e| format!("read stdin: {e}"))?;
            return Ok(Some(buf));
        }
        return std::fs::read_to_string(&path)
            .map(Some)
            .map_err(|e| format!("{path}: {e}"));
    }
    if let Some(remote) = flag(args, "--on-printer") {
        let name = flag(args, "--printer").ok_or("--on-printer needs --printer NAME")?;
        let printer = cfg
            .printer(&name)
            .ok_or_else(|| format!("no printer {name:?} in the config"))?;
        let http = Http::new(std::time::Duration::from_secs(60));
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        return runtime
            .block_on(pl_printers::download_gcode(
                &http,
                printer,
                &remote,
                cfg.web.max_gcode_bytes,
            ))
            .map(Some)
            .map_err(|e| e.to_string());
    }
    Ok(None)
}

/// Load every `--image` argument, sniffing the type from bytes rather than from
/// the extension, because the endpoint cares about the former.
fn images_from(args: &[String], cfg: &Config) -> Result<Vec<Image>, String> {
    let mut out = Vec::new();
    for i in 0..args.len() {
        if args[i] != "--image" {
            continue;
        }
        let Some(path) = args.get(i + 1) else {
            continue;
        };
        if out.len() >= cfg.web.max_images {
            return Err(format!(
                "web.max_images is {}, so {} is one too many",
                cfg.web.max_images, path
            ));
        }
        let bytes = std::fs::read(path).map_err(|e| format!("{path}: {e}"))?;
        if bytes.len() > cfg.web.max_image_bytes {
            return Err(format!(
                "{path} is {} MiB, over the {} MiB limit",
                bytes.len() / 1048576 + 1,
                cfg.web.max_image_bytes / 1048576
            ));
        }
        let media = pl_web::sniff(&bytes)
            .ok_or_else(|| format!("{path} is not a JPEG, PNG, WebP or GIF"))?;
        let name = Path::new(path)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.clone());
        out.push(Image::from_bytes(&name, media, &bytes));
    }
    Ok(out)
}

/// The melt ceiling to grade the program against: a printer's measured value, or
/// an explicit `--flow-ceiling`, or nothing at all. A file analyzed on its own
/// has no ceiling, and the digest says so by omitting the flow verdict — that is
/// the honest representation of "we do not know what this hotend can melt".
fn ceiling_for(
    args: &[String],
    cfg: &Config,
    printer: Option<&pl_config::Printer>,
) -> Option<(f64, bool)> {
    if let Some(v) = flag(args, "--flow-ceiling") {
        return match v.parse::<f64>() {
            Ok(v) => Some((v, false)),
            Err(_) => None,
        };
    }
    printer.map(|p| cfg.ceiling_for(p))
}

/// Diagnose from the command line and print the same report the page renders.
pub fn diagnose_cmd(args: &[String]) -> Result<(), String> {
    // `--no-llm` with no `--printer` reaches neither network, so it must not be
    // held hostage by a missing config: that is the first command anyone runs.
    let no_llm = args.iter().any(|a| a == "--no-llm") && flag(args, "--printer").is_none();
    let cfg = match config_from_args(args) {
        Ok(cfg) => cfg,
        Err(e) if no_llm => {
            eprintln!("(no config; analysing the file on its own: {e})");
            Config::offline()
        }
        Err(e) => return Err(e),
    };
    let program = program_from(args, &cfg)?.ok_or(
        "nothing to diagnose: --gcode FILE.gcode (or - for stdin), or --on-printer PATH with --printer NAME",
    )?;
    if program.trim().is_empty() {
        return Err("the program is empty".into());
    }
    let images = images_from(args, &cfg)?;

    // The no-model dry run: show the evidence that would be sent. This is the
    // command that answers "did my feature digest actually catch the bad layer"
    // without spending a minute on a GPU.
    if args.iter().any(|a| a == "--no-llm") {
        let printer = flag(args, "--printer").and_then(|n| cfg.printer(&n));
        let mut ev = study_with(
            &program,
            printer,
            ceiling_for(args, &cfg, printer),
            |profile| cfg.filament_for(profile),
        )
        .evidence;
        ev.notes = flag(args, "--notes");
        ev.image_count = images.len();
        ev.images_delivered = cfg.llm.send_images && !images.is_empty();
        // `--prompt` goes one step further than the evidence: the words
        // themselves, exactly as a model would be handed them.
        if args.iter().any(|a| a == "--prompt") {
            let instructions = pl_diagnose::instructions(&cfg);
            let user = pl_diagnose::user_text(&ev);
            outln!("{instructions}");
            outln!("---- user turn ----");
            outln!("{user}");
            eprintln!(
                "instructions {} bytes, user turn {} bytes; the file itself is {}",
                instructions.len(),
                user.len(),
                program.len()
            );
            return Ok(());
        }
        let json = serde_json::to_value(&ev).map_err(|e| e.to_string())?;
        outln!(
            "{}",
            serde_json::to_string_pretty(&json).unwrap_or_default()
        );
        eprintln!(
            "evidence is {} bytes of JSON; the file itself is {}",
            json.to_string().len(),
            program.len()
        );
        eprintln!(
            "instructions would be {} bytes; catalog has {} settings",
            pl_diagnose::instructions(&cfg).len(),
            pl_orca::catalog().len()
        );
        return Ok(());
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("runtime: {e}"))?;
    let printer = flag(args, "--printer");
    let notes = flag(args, "--notes");
    let report = runtime
        .block_on(async move {
            let engine = Engine {
                cfg: cfg.clone(),
                moonraker: Http::new(std::time::Duration::from_secs(30)),
                llm: ResponsesApi::new(cfg.llm.clone()),
            };
            let ask = Ask {
                source: None,
                printer: printer.clone(),
                filename: if program_from_is_local(args) {
                    flag(args, "--on-printer")
                } else {
                    None
                },
                program: Some(program.clone()),
                notes: notes.clone(),
                images: images.clone(),
            };
            engine.diagnose(&ask).await
        })
        .map_err(|e| e.to_string())?;

    if args.iter().any(|a| a == "--json") {
        outln!(
            "{}",
            serde_json::to_string_pretty(&report.to_json()).unwrap_or_default()
        );
    } else {
        out!("{}", report.summary_text());
    }
    if let Some(out) = flag(args, "--out") {
        std::fs::write(&out, report.summary_text()).map_err(|e| format!("write {out}: {e}"))?;
        eprintln!("wrote {out}");
    }
    if let Some(out) = flag(args, "--orca-json") {
        std::fs::write(
            &out,
            serde_json::to_string_pretty(&report.orca_patch()).unwrap_or_default(),
        )
        .map_err(|e| format!("write {out}: {e}"))?;
        eprintln!("wrote {out}");
    }
    Ok(())
}

/// Whether the program came from a local file (so `filename` should stay unset).
fn program_from_is_local(args: &[String]) -> bool {
    !args.iter().any(|a| a == "--on-printer")
}

/// Print the OrcaSlicer catalog the model is allowed to name.
///
/// `--key flow` resolves one name the way the validator does, which is the
/// quickest way to settle an argument about whether a setting exists.
pub fn orca_cmd(args: &[String]) -> Result<(), String> {
    if let Some(key) = flag(args, "--key") {
        return match pl_orca::find(&key) {
            Some(s) => {
                outln!("{}", serde_json::to_string_pretty(&s).unwrap_or_default());
                Ok(())
            }
            None => Err(format!(
                "{key:?} is not an OrcaSlicer setting in the catalog"
            )),
        };
    }
    let catalog = pl_orca::catalog();
    if args.iter().any(|a| a == "--json") {
        outln!(
            "{}",
            serde_json::to_string_pretty(&catalog).unwrap_or_default()
        );
        return Ok(());
    }
    outln!(
        "{:<38} {:<26} {:>8} {:<10} DIALOG",
        "KEY",
        "UI PATH",
        "UNIT",
        "RUNTIME"
    );
    for s in &catalog {
        outln!(
            "{:<38} {:<26} {:>8} {:<10} {}",
            s.key,
            s.label,
            if s.unit.is_empty() { "-" } else { s.unit },
            s.tunable
                .map(|t| format!("{t:?}"))
                .unwrap_or_else(|| "-".into()),
            s.scope.pane(),
        );
    }
    outln!(
        "\n{} settings; {} can be tested at runtime without a re-slice",
        catalog.len(),
        catalog.iter().filter(|s| s.runtime_testable()).count()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_local_program_means_no_remote_filename() {
        assert!(program_from_is_local(&args(&["--gcode", "x.gcode"])));
        assert!(!program_from_is_local(&args(&[
            "--on-printer",
            "benchy.gcode"
        ])));
    }

    #[test]
    fn diagnose_without_a_program_says_what_is_missing() {
        // No config is needed for this message, and the command must not panic on
        // an empty argv.
        let err = diagnose_cmd(&args(&["--config", "nonexistent-printlab.json"])).unwrap_err();
        assert!(
            err.contains("nothing to diagnose") || err.contains("nonexistent"),
            "{err}"
        );
    }

    #[test]
    fn images_are_measured_not_assumed() {
        let dir = std::env::temp_dir().join(format!("plcli-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let good = dir.join("shot.png");
        std::fs::write(
            &good,
            [0x89u8, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 0, 1],
        )
        .unwrap();
        let bad = dir.join("notimage.txt");
        std::fs::write(&bad, b"hello").unwrap();
        let cfg = Config::from_json(
            r#"{"printers":[{"name":"a","url":"http://h"}],"llm":{"base_url":"http://l/v1","model":"m"}}"#,
            "test",
        )
        .unwrap();

        let imgs = images_from(&args(&["--image", good.to_str().unwrap()]), &cfg).unwrap();
        assert_eq!(imgs.len(), 1);
        assert_eq!(imgs[0].media_type, "image/png");
        assert_eq!(imgs[0].name, "shot.png");

        let err = images_from(&args(&["--image", bad.to_str().unwrap()]), &cfg).unwrap_err();
        assert!(err.contains("notimage.txt"), "{err}");

        let too_many = args(&[
            "--image",
            good.to_str().unwrap(),
            "--image",
            good.to_str().unwrap(),
            "--image",
            good.to_str().unwrap(),
            "--image",
            good.to_str().unwrap(),
            "--image",
            good.to_str().unwrap(),
            "--image",
            good.to_str().unwrap(),
            "--image",
            good.to_str().unwrap(),
        ]);
        let mut small = cfg.clone();
        small.web.max_images = 6;
        assert!(images_from(&too_many, &small).is_err(), "7 > 6");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
