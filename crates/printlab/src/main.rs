//! `printlab` — the command-line edge of the loop.
//!
//! Every subcommand is a thin wrapper over one crate, so the pieces stay usable
//! from a Klipper macro or a shell script without going through the controller.
//! `serve` is the product; the rest are the instruments it is built from, kept
//! reachable because a bug is usually in one of them, not in the glue.

mod diagnose;
mod serve;

use pl_gcode::{features, flow::FlowCeiling, Extruder};
use pl_patterns::{Artifact, CornerGrid, LineWidthStrip, Machine};
use std::io::Read;
use std::process::ExitCode;

const USAGE: &str = "\
printlab — closed-loop Klipper print debugger

USAGE
    printlab <command> [args]

COMMANDS
    serve [--config FILE] [--bind HOST:PORT] [--model ID] [--static DIR]
    serve --demo [--bind HOST:PORT] [--static DIR]
        Run the web service: pick a printer, pick its G-code, drop photos, get
        the OrcaSlicer settings to change. Config from --config, then
        $PRINTLAB_CONFIG, then ./config/printlab.json, then the environment
        (PRINTLAB_PRINTERS, PRINTLAB_LLM_BASE_URL, PRINTLAB_LLM_API_KEY,
        PRINTLAB_MODEL). Serves on web.bind; no auth — keep it on the LAN.
        --demo runs the same service on a built-in printer, a built-in print
        that failed and a scripted model: no config is read, nothing is
        contacted and nothing is written, so the page can be tried with nothing
        plugged in. It listens on 127.0.0.1:8130 unless --bind says otherwise.
        --static DIR serves the page's files from a directory, read on every
        request, instead of from the binary: edit, reload, look.

    ping [URL]
        GET /healthz and exit nonzero if the service is not answering. This is
        the Docker health check; it needs no curl in the image. Default URL is
        http://127.0.0.1:8130/healthz.

    doctor [--config FILE]
        Ask every printer and the model endpoint whether they are there, and
        print the resolved configuration. Run this in the container before
        blaming the diagnosis for a typo'd URL.

    reports export [--record PATH] [--out FILE]
        Write every kept report as JSON Lines, oldest first: one line each, in
        the format the record file had before reports moved to SQLite. Safe
        while the service runs. --record is the path in web.record_path.

    diagnose (--gcode FILE|- | --on-printer PATH --printer NAME)
             [--image PHOTO]... [--notes TEXT] [--printer NAME]
             [--flow-ceiling MM3_S] [--json] [--out REPORT.md]
             [--orca-json CHANGES.json] [--no-llm [--prompt]]
        One diagnosis from the shell — the same pipeline the page runs.
        --no-llm stops at the evidence and prints the JSON that would have been
        sent, which is how you check what the model actually got; add --prompt
        to print the words themselves, instructions and all. --flow-ceiling
        grades the requested flow when no printer is configured; without either,
        the digest carries no flow verdict rather than an invented one.

    orca [--json] [--key NAME]
        Print the OrcaSlicer setting catalog the model is allowed to name. With
        --key, resolve one name (including the aliases models type) or fail.

    features <file.gcode> [--flow-ceiling MM3_S] [--no-layers]
        Emit the physical quantities of a program as JSON. This is what a model
        should be given, instead of the file. Use --flow-ceiling to get the
        melt-limit verdict; measure yours rather than guessing it. Add
        --no-layers for a tall print, where the per-layer array swamps the
        summary: 2000 layers is not a few kilobytes.

    quote <file.gcode> --byte N [--context LINES]
        Print the lines around a byte offset, for quoting the exact perimeter
        chain that produced a defect.

    sweep <artifact> [--out FILE]
        Generate a calibration artifact that sweeps one parameter within a
        single print. Artifacts: line-width, corners.

    plan
        Run the state machine over a worked example and print the action trace.
        No printer, no camera, no API key: the point is to show that the loop's
        reasoning is deterministic and testable.

    ledger <file.jsonl>
        Summarise recorded experiments and their dose-response curves.

    check <file.gcode> [--flow-ceiling MM3_S]
        Nonzero exit if the program exceeds a flow ceiling. For pre-flight hooks.

SEE ALSO
    docs/DESIGN.md for why it is split this way, docs/SERVICE.md for the web
    product, docs/LOOP.md for the protocol, docker-compose.yml to run it.
";

/// Write one line to stdout without panicking when the reader has stopped
/// listening.
///
/// `printlab orca | head`, `printlab plan | grep -q`, and every pipe in
/// `scripts/smoke.sh` close the read end while we are still writing. `println!`
/// turns that into a panic with `failed printing to stdout: Broken pipe`, which
/// is a bug in a command-line tool: the reader hanging up is normal, and the
/// usual reason is that they got what they came for.
///
/// SIGPIPE would be the one-call fix, but setting a signal handler needs
/// `unsafe` and this workspace forbids it — so the error is handled where it
/// happens instead, and the process exits 0 the way `yes | head` expects.
pub fn write_out(text: &str, newline: bool) {
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut lock = stdout.lock();
    let wrote = lock
        .write_all(text.as_bytes())
        .and_then(|()| {
            if newline {
                lock.write_all(b"\n")
            } else {
                Ok(())
            }
        })
        .and_then(|()| lock.flush());
    if let Err(e) = wrote {
        if e.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        eprintln!("error: stdout: {e}");
    }
}

/// `println!` that survives a closed pipe. See [`write_out`].
#[macro_export]
macro_rules! outln {
    () => { $crate::write_out("", true) };
    ($($arg:tt)*) => { $crate::write_out(&format!($($arg)*), true) };
}

/// `print!` that survives a closed pipe. See [`write_out`].
#[macro_export]
macro_rules! out {
    ($($arg:tt)*) => { $crate::write_out(&format!($($arg)*), false) };
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let Some(command) = argv.first().map(String::as_str) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    match dispatch(command, &argv[1..]) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

fn dispatch(command: &str, args: &[String]) -> Result<(), String> {
    match command {
        "serve" => serve::serve_cmd(args),
        "ping" => serve::ping_cmd(args),
        "doctor" => serve::doctor_cmd(args),
        "reports" => serve::reports_cmd(args),
        "diagnose" => diagnose::diagnose_cmd(args),
        "orca" => diagnose::orca_cmd(args),
        "features" => features_cmd(args),
        "quote" => quote_cmd(args),
        "sweep" => sweep_cmd(args),
        "plan" => {
            out!("{}", pl_loop::demo_trace());
            Ok(())
        }
        "ledger" => ledger_cmd(args),
        "check" => check_cmd(args),
        "help" | "--help" | "-h" => {
            outln!("{USAGE}");
            Ok(())
        }
        other => Err(format!("unknown command {other:?}; try `printlab help`")),
    }
}

fn flag(args: &[String], name: &str) -> Option<String> {
    args.iter()
        .position(|a| a == name)
        .and_then(|i| args.get(i + 1))
        .cloned()
}

fn read_program(path: &str) -> Result<String, String> {
    let mut buf = String::new();
    if path == "-" {
        std::io::stdin()
            .read_to_string(&mut buf)
            .map_err(|e| e.to_string())?;
        return Ok(buf);
    }
    std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))
}

fn features_cmd(args: &[String]) -> Result<(), String> {
    let path = args.first().ok_or("features <file.gcode>")?;
    let program = read_program(path)?;
    let ceiling = flag(args, "--flow-ceiling")
        .map(|v| v.parse::<f64>().map_err(|e| format!("--flow-ceiling: {e}")))
        .transpose()?
        .map(FlowCeiling::flat);
    let mut f = features::analyze(&program, &Extruder::default(), ceiling.as_ref());
    if args.iter().any(|a| a == "--no-layers") {
        // Keep the aggregate numbers, drop the per-layer array. The byte offsets
        // in `flow` still point at the worst line.
        f.layer_stats.clear();
    }
    outln!("{}", f.to_json());
    if let Some(flow) = &f.flow {
        eprintln!("{}", flow.summary());
    }
    // The reading, held against the totals the slicer wrote in the file.
    let check = pl_gcode::Check::of(&f, &pl_gcode::SlicerInfo::read(&program).declared);
    if check.made() {
        if check.agrees() {
            eprintln!("check: {}", check.agreement());
        } else {
            eprintln!("check: MISMATCH: {}", check.problems().join("; "));
        }
    }
    Ok(())
}

fn quote_cmd(args: &[String]) -> Result<(), String> {
    let path = args.first().ok_or("quote <file.gcode> --byte N")?;
    let program = read_program(path)?;
    let byte: usize = flag(args, "--byte")
        .ok_or("missing --byte")?
        .parse()
        .map_err(|e| format!("--byte: {e}"))?;
    let context: usize = flag(args, "--context")
        .map(|v| v.parse().unwrap_or(20))
        .unwrap_or(20);
    let before = program[..byte.min(program.len())].matches('\n').count();
    let start = before.saturating_sub(context);
    for (i, line) in program.lines().enumerate().skip(start).take(context * 2) {
        let marker = if i + 1 == before + 1 { "->" } else { "  " };
        outln!("{marker} {i:6} {line}");
    }
    Ok(())
}

fn sweep_cmd(args: &[String]) -> Result<(), String> {
    let which = args.first().map(String::as_str).unwrap_or("line-width");
    let m = Machine::default();
    let out = flag(args, "--out");
    // `id()` and `metric()` come from the `Artifact` trait: the point of a sweep
    // is that you know, before printing, which number you are buying.
    let (program, id, metric, regions) = match which {
        "line-width" => {
            let a = LineWidthStrip::default();
            let n = a.regions().len();
            (pl_patterns::gcode(&a, &m, &["G28"]), a.id(), a.metric(), n)
        }
        "corners" => {
            let a = CornerGrid::default();
            let n = a.regions().len();
            (pl_patterns::gcode(&a, &m, &["G28"]), a.id(), a.metric(), n)
        }
        other => {
            return Err(format!(
                "unknown artifact {other:?}; try line-width or corners"
            ));
        }
    };
    eprintln!("{id}: measures {metric} in {regions} regions");
    match out {
        Some(path) => {
            std::fs::write(&path, &program).map_err(|e| format!("{path}: {e}"))?;
            eprintln!("wrote {path} ({} lines)", program.lines().count());
        }
        None => out!("{program}"),
    }
    Ok(())
}

fn ledger_cmd(args: &[String]) -> Result<(), String> {
    let path = args.first().ok_or("ledger <file.jsonl>")?;
    let ledger = pl_ledger::Ledger::load(std::path::Path::new(path)).map_err(|e| e.to_string())?;
    for e in ledger.all() {
        let decision = e
            .decision
            .as_ref()
            .map(|d| format!("{}", d.accepted))
            .unwrap_or_else(|| "pending".into());
        outln!(
            "{}  {:<20} {} -> {}  [{}] {}",
            e.id,
            e.change.param,
            e.change.from,
            e.change.to,
            decision,
            e.measurements
                .iter()
                .map(|m| format!("{}={:.3}±{:.3}", m.metric, m.value, m.uncertainty))
                .collect::<Vec<_>>()
                .join(" ")
        );
    }
    let mut params: Vec<&str> = ledger
        .all()
        .iter()
        .map(|e| e.change.param.as_str())
        .collect();
    params.sort_unstable();
    params.dedup();
    for p in params {
        for m in ["line_width_mm", "corner_radius_mm"] {
            let curve = ledger.dose_response(p, m);
            if curve.len() >= 2 {
                outln!("dose-response {p} -> {m}: {:?}", curve);
            }
        }
    }
    Ok(())
}

fn check_cmd(args: &[String]) -> Result<(), String> {
    let path = args.first().ok_or("check <file.gcode>")?;
    let program = read_program(path)?;
    let ceiling = flag(args, "--flow-ceiling")
        .and_then(|v| v.parse().ok())
        .unwrap_or(14.0);
    let report =
        pl_gcode::flow::analyze(&program, &Extruder::default(), &FlowCeiling::flat(ceiling));
    outln!("{}", report.summary());
    if report.has_violations() {
        Err("flow ceiling exceeded".into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_commands_are_an_error_not_a_panic() {
        assert!(dispatch("frobnicate", &[]).is_err());
    }

    #[test]
    fn help_works() {
        assert!(dispatch("help", &[]).is_ok());
    }

    #[test]
    fn features_needs_a_file() {
        assert!(features_cmd(&[]).is_err());
    }

    #[test]
    fn flags_are_read_by_name() {
        let args = vec![
            "x.gcode".to_string(),
            "--flow-ceiling".to_string(),
            "12".to_string(),
        ];
        assert_eq!(flag(&args, "--flow-ceiling").as_deref(), Some("12"));
        assert_eq!(flag(&args, "--missing"), None);
    }

    #[test]
    fn the_new_commands_are_wired_into_dispatch() {
        // A path that cannot exist, so no test can start a server or reach a
        // network: the commands must fail on the missing file, not on routing.
        for cmd in ["serve", "doctor", "diagnose"] {
            let err = dispatch(
                cmd,
                &["--config".into(), "/nonexistent/printlab.json".into()],
            )
            .expect_err("a missing config is an error, not a silent success");
            assert!(
                !err.contains("unknown command"),
                "{cmd} is not dispatched: {err}"
            );
            assert!(err.contains("nonexistent"), "{cmd}: {err}");
        }
    }

    #[test]
    fn orca_resolves_the_names_a_model_would_type() {
        assert!(dispatch("orca", &["--key".into(), "flow".into()]).is_ok());
        assert!(dispatch("orca", &["--key".into(), "made_up_knob".into()]).is_err());
        assert!(dispatch("orca", &["--json".into()]).is_ok());
        assert!(dispatch("orca", &[]).is_ok());
    }
}
