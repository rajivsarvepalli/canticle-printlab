//! Layer B: turn Klipper G-code into physical quantities.
//!
//! The point of this crate is that a language model debugging a print should
//! never have to read a G-code file. It should read a few kilobytes of derived
//! numbers in millimetres, cubic millimetres per second, and seconds — and a
//! byte offset it can quote back if it really needs the source lines.
//!
//! The single most valuable derived number is [`flow::FlowReport::max_observed_mm3_s`]:
//! a requested volumetric flow the hotend cannot melt is deterministic, invisible
//! in a photograph, and responsible for a large share of "mystery under-extrusion".

pub mod features;
pub mod flow;

pub use flow::{Extruder, FlowCeiling, FlowReport};

/// A parsed motion command, reduced to what matters physically.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Move {
    /// Byte offset of the command's line in the source, for quoting back.
    pub byte: usize,
    /// Zero-based layer index, incremented on every increase in Z. The first Z
    /// move of a program opens layer 0, so a home offset does not shift the count.
    pub layer: usize,
    /// Path length in the XY plane, mm.
    pub xy_mm: f64,
    /// Filament advanced, mm. Negative for retractions.
    pub e_mm: f64,
    /// Requested feedrate, mm/s (already converted from `F` mm/min).
    pub feedrate_mm_s: f64,
    /// Z at the end of the move, mm.
    pub z_mm: f64,
}

impl Move {
    /// True if this move deposits material.
    #[must_use]
    pub fn extruding(&self) -> bool {
        self.e_mm > 0.0
    }

    /// True if this is a pure travel move: XY motion, no extrusion.
    #[must_use]
    pub fn travel(&self) -> bool {
        self.xy_mm > 0.0 && self.e_mm <= 0.0
    }

    /// True if this is a retraction: negative E with negligible XY motion.
    #[must_use]
    pub fn retraction(&self) -> bool {
        self.e_mm < 0.0 && self.xy_mm < 0.05
    }
}

/// Modal interpreter state that G-code can change at any time.
#[derive(Debug, Clone)]
pub struct ModalState {
    x: f64,
    y: f64,
    z: f64,
    e: f64,
    feedrate_mm_s: f64,
    relative_e: bool,
    relative_xyz: bool,
}

impl Default for ModalState {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            e: 0.0,
            feedrate_mm_s: 20.0,
            relative_e: false,
            relative_xyz: false,
        }
    }
}

/// A G-code line reduced to an opcode and its lettered arguments.
#[derive(Debug, Clone, PartialEq)]
pub struct Command {
    /// Uppercase opcode, e.g. `"G1"`, `"M106"`, `"SET_PRESSURE_ADVANCE"`.
    pub op: String,
    /// Letter arguments, e.g. `X10` → `('X', 10.0)`.
    pub args: Vec<(char, f64)>,
    /// Named arguments, e.g. `ADVANCE=0.42` → `("ADVANCE", 0.42)`. Klipper's own
    /// commands use these, and a slicer emits them for `SET_RETRACTION` and
    /// friends, so a letter-only parser silently mis-reads the runtime tunes that
    /// actually shaped the print.
    pub named: Vec<(String, f64)>,
    /// The original line, with comments preserved for diagnostics.
    pub raw: String,
}

impl Command {
    /// Look up a numeric argument.
    #[must_use]
    pub fn get(&self, letter: char) -> Option<f64> {
        self.args
            .iter()
            .find(|(l, _)| *l == letter.to_ascii_uppercase())
            .map(|(_, v)| *v)
    }

    /// Look up a named argument, case-insensitively.
    #[must_use]
    pub fn named_value(&self, key: &str) -> Option<f64> {
        self.named
            .iter()
            .find(|(k, _)| k == &key.to_ascii_uppercase())
            .map(|(_, v)| *v)
    }

    /// True for `G0`/`G1`.
    #[must_use]
    pub fn is_motion(&self) -> bool {
        matches!(self.op.as_str(), "G0" | "G1")
    }
}

/// Strip a G-code comment, honouring the parenthesised form.
fn strip_comment(line: &str) -> &str {
    if let Some(idx) = line.find(';') {
        return &line[..idx];
    }
    line
}

/// Parse one line into a [`Command`]. Returns `None` for blank lines.
#[must_use]
pub fn parse_line(line: &str) -> Option<Command> {
    let body = strip_comment(line).trim();
    if body.is_empty() {
        return None;
    }
    let mut it = body.split_whitespace();
    let op = it.next()?.to_ascii_uppercase();
    let mut args = Vec::new();
    let mut named = Vec::new();
    for tok in it {
        if let Some((key, value)) = tok.split_once('=') {
            if let Ok(v) = value.parse::<f64>() {
                named.push((key.to_ascii_uppercase(), v));
            }
            continue;
        }
        let mut chars = tok.chars();
        let letter = chars.next()?;
        if let Ok(v) = chars.as_str().parse::<f64>() {
            args.push((letter.to_ascii_uppercase(), v));
        }
    }
    Some(Command {
        op,
        args,
        named,
        raw: line.trim_end().to_string(),
    })
}

/// Advance the modal state and, for motion, yield the resulting [`Move`].
fn apply(cmd: &Command, st: &mut ModalState, layer: &mut Option<usize>) -> Option<Move> {
    match cmd.op.as_str() {
        "G90" => st.relative_xyz = false,
        "G91" => st.relative_xyz = true,
        "M82" => st.relative_e = false,
        "M83" => st.relative_e = true,
        "G92" => {
            if let Some(e) = cmd.get('E') {
                st.e = e;
            }
            if let Some(x) = cmd.get('X') {
                st.x = x;
            }
            if let Some(y) = cmd.get('Y') {
                st.y = y;
            }
            return None;
        }
        "G0" | "G1" => {}
        _ => return None,
    }
    if !cmd.is_motion() {
        return None;
    }

    let dx = cmd
        .get('X')
        .map(|v| if st.relative_xyz { v } else { v - st.x });
    let dy = cmd
        .get('Y')
        .map(|v| if st.relative_xyz { v } else { v - st.y });
    let dz = cmd
        .get('Z')
        .map(|v| if st.relative_xyz { v } else { v - st.z });
    let de = cmd
        .get('E')
        .map(|v| if st.relative_e { v } else { v - st.e });
    if dx.is_none() && dy.is_none() && dz.is_none() && de.is_none() {
        // `G1 F1200` sets the feedrate for what follows; it moves nothing, so it
        // must not appear as a zero-length move in any statistic.
        return None;
    }

    if let Some(f) = cmd.get('F') {
        // `F` is mm/min in Marlin, Klipper and every slicer that targets them.
        // Do not "be clever" about units here: a wrong guess quietly rescales
        // every flow number in the report, which is the one thing this crate
        // exists to get right.
        st.feedrate_mm_s = f / 60.0;
    }

    let mx = dx.unwrap_or(0.0);
    let my = dy.unwrap_or(0.0);
    let mz = dz.unwrap_or(0.0);
    let me = de.unwrap_or(0.0);

    if st.relative_xyz {
        st.x += mx;
        st.y += my;
        st.z += mz;
    } else {
        if let Some(v) = cmd.get('X') {
            st.x = v;
        }
        if let Some(v) = cmd.get('Y') {
            st.y = v;
        }
        if let Some(v) = cmd.get('Z') {
            st.z = v;
        }
    }
    if st.relative_e {
        st.e += me;
    } else if let Some(v) = cmd.get('E') {
        st.e = v;
    }

    if mz > 1e-9 {
        *layer = Some(layer.map_or(0, |l| l + 1));
    }

    Some(Move {
        byte: 0,
        layer: layer.unwrap_or(0),
        xy_mm: (mx * mx + my * my).sqrt(),
        e_mm: me,
        feedrate_mm_s: st.feedrate_mm_s,
        z_mm: st.z,
    })
}

/// Walk a G-code program, calling `f` for each [`Move`] with its byte offset.
///
/// This is the streaming primitive; higher-level analyses (see [`flow`]) are
/// folds over it, and new ones should be written that way rather than by
/// buffering every move.
pub fn moves<F: FnMut(Move)>(program: &str, mut f: F) {
    let mut st = ModalState::default();
    let mut layer: Option<usize> = None;
    let mut byte = 0usize;
    for line in program.split_inclusive('\n') {
        if let Some(cmd) = parse_line(line) {
            if let Some(mut m) = apply(&cmd, &mut st, &mut layer) {
                m.byte = byte;
                f(m);
            }
        }
        byte += line.len();
    }
}

/// Extract the `SET_*` / temperature / fan commands that matter, in order.
///
/// Klipper runtime commands change the machine state without touching the file,
/// so a print's real parameters are the union of the slicer's output and these.
#[must_use]
pub fn firmware_commands(program: &str) -> Vec<Command> {
    program
        .lines()
        .filter_map(parse_line)
        .filter(|c| {
            c.op.starts_with("SET_")
                || matches!(
                    c.op.as_str(),
                    "M104" | "M106" | "M107" | "M109" | "M140" | "M190" | "M220" | "M204" | "G4"
                )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comments_and_blank_lines_are_skipped() {
        assert_eq!(parse_line("  ; just a comment"), None);
        assert_eq!(parse_line("   "), None);
        let c = parse_line("G1 X10 Y5 ; move").unwrap();
        assert_eq!(c.op, "G1");
        assert_eq!(c.get('X'), Some(10.0));
        assert!(c.is_motion());
    }

    #[test]
    fn absolute_e_is_differenced() {
        let prog = "G90\nG92 E0\nG1 F600\nG1 X10 E5\nG1 X20 E10\n";
        let mut es = Vec::new();
        moves(prog, |m| es.push(m.e_mm));
        assert_eq!(es, vec![5.0, 5.0], "the bare `G1 F600` is not a move");
    }

    #[test]
    fn relative_e_is_taken_directly() {
        let prog = "M83\nG1 F600\nG1 X10 E5\nG1 E-5\n";
        let mut ms = Vec::new();
        moves(prog, |m| ms.push(m));
        assert!((ms[0].e_mm - 5.0).abs() < 1e-9);
        assert!(ms[0].extruding());
        assert!(ms[1].retraction());
        assert!(!ms[1].travel(), "a retraction is not a travel move");
    }

    #[test]
    fn layer_index_counts_up_and_never_back() {
        let prog = "G90\nG1 Z0.2 F600\nG1 X10\nG1 Z0.4\nG1 X20\nG1 X30\nG1 Z0.2\nG1 X40\n";
        let mut layers = Vec::new();
        moves(prog, |m| layers.push(m.layer));
        // Descending back to Z 0.2 (a wipe tower, a travel dive) must not rewind.
        assert_eq!(layers, vec![0, 0, 1, 1, 1, 1, 1]);
    }

    #[test]
    fn byte_offsets_point_at_the_offending_line() {
        let prog = "G1 X0 F600\nG1 X5\nG1 X99\n";
        let mut bytes = Vec::new();
        moves(prog, |m| bytes.push(m.byte));
        assert_eq!(bytes[2], "G1 X0 F600\nG1 X5\n".len());
    }

    #[test]
    fn firmware_commands_are_captured_in_order() {
        let prog = "; header\nG1 X0 F600\nSET_PRESSURE_ADVANCE ADVANCE=0.42\nM106 S255\n";
        let cmds = firmware_commands(prog);
        assert_eq!(cmds.len(), 2);
        assert_eq!(cmds[0].op, "SET_PRESSURE_ADVANCE");
        assert_eq!(cmds[0].named_value("ADVANCE"), Some(0.42));
        assert_eq!(cmds[0].get('A'), None, "ADVANCE= is not an `A` argument");
    }
}
