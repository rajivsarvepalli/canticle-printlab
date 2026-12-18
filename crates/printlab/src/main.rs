//! `printlab` — the command-line edge of the loop.
//!
//! Every subcommand is a thin wrapper over one crate, so the pieces stay usable
//! from a Klipper macro or a shell script without going through the controller.

use pl_gcode::{Extruder, features, flow::FlowCeiling};
use pl_patterns::{Artifact, CornerGrid, LineWidthStrip, Machine};
use std::io::Read;
use std::process::ExitCode;

const USAGE: &str = "\
printlab — closed-loop Klipper print debugger

USAGE
    printlab <command> [args]

COMMANDS
    features <file.gcode> [--flow-ceiling MM3_S]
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

    check <file.gcode>
        Nonzero exit if the program exceeds a flow ceiling. For pre-flight hooks.

SEE ALSO
    docs/DESIGN.md for why it is split this way, docs/LOOP.md for the protocol.
";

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
        "features" => features_cmd(args),
        "quote" => quote_cmd(args),
        "sweep" => sweep_cmd(args),
        "plan" => {
            print!("{}", pl_loop::demo_trace());
            Ok(())
        }
        "ledger" => ledger_cmd(args),
        "check" => check_cmd(args),
        "help" | "--help" | "-h" => {
            println!("{USAGE}");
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
    println!("{}", f.to_json());
    if let Some(flow) = &f.flow {
        eprintln!("{}", flow.summary());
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
        println!("{marker} {i:6} {line}");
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
            ))
        }
    };
    eprintln!("{id}: measures {metric} in {regions} regions");
    match out {
        Some(path) => {
            std::fs::write(&path, &program).map_err(|e| format!("{path}: {e}"))?;
            eprintln!("wrote {path} ({} lines)", program.lines().count());
        }
        None => print!("{program}"),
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
        println!(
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
                println!("dose-response {p} -> {m}: {:?}", curve);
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
    println!("{}", report.summary());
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
}
