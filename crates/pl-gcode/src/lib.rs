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
//!
//! Everything is a fold over [`walk`], which reads a program once and reports
//! each motion command together with what the slicer said about it: which
//! feature it belongs to, which object, how wide the line is, and whether the
//! filament was pulled back when it started. A slicer writes all of that into
//! the file as comments, and a parser that skips comments throws away the half
//! of the evidence that says *why* a move exists.

pub mod check;
pub mod features;
pub mod flow;
pub mod raster;
pub mod slicer;

pub use check::Check;
pub use flow::{Extruder, FlowCeiling, FlowReport};
pub use slicer::{Declared, Feature, SlicerInfo};

/// A parsed motion command, reduced to what matters physically.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Move {
    /// Byte offset of the command's line in the source, for quoting back.
    pub byte: usize,
    /// Zero-based layer index.
    ///
    /// When the slicer marked its layers (`;LAYER_CHANGE`, `;LAYER:n`) the index
    /// is the marker count, so a Z hop on a travel cannot be mistaken for a new
    /// layer. Without markers a layer opens when plastic is first laid above
    /// everything laid before it.
    pub layer: usize,
    /// Path length in the XY plane, mm. For an arc this is the arc, not the chord.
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

/// What a move did, once the retraction state is taken into account.
///
/// `G1 E1.2` is filament laid down after a purge and filament merely pushed
/// back to the nozzle after a retraction; only the state before it tells the
/// two apart, and counting the second as the first adds metres of plastic that
/// were never printed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// XY motion that lays plastic.
    Extrude,
    /// XY motion with no extrusion.
    Travel,
    /// XY motion that pulls filament back: the wipe at the end of a line.
    Wipe,
    /// Filament pulled back with the nozzle still, or a firmware `G10`.
    Retract,
    /// Filament pushed back to where it was, or a firmware `G11`.
    Unretract,
    /// Filament pushed out with the nozzle still and nothing to recover.
    Prime,
    /// Z only, or a command that moved nothing.
    Lift,
}

/// One motion command, with everything the file said about it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Step {
    /// The physical move.
    pub mv: Move,
    /// What the move did.
    pub kind: Kind,
    /// XY at the start, mm.
    pub from: (f64, f64),
    /// XY at the end, mm.
    pub to: (f64, f64),
    /// What the slicer was drawing, from its `;TYPE:` comments.
    pub feature: Feature,
    /// Which object, as an index into [`Walk::objects`], when the file labels them.
    pub object: Option<u16>,
    /// Line width the slicer announced, mm. `0.0` when it never did.
    pub width_mm: f64,
    /// Z the current layer is printed at, mm.
    pub layer_z_mm: f64,
    /// Filament already pulled back when this move began, mm.
    pub retracted_mm: f64,
    /// A layer had begun. False for the start G-code before the slicer's
    /// first layer: a purge line there is filament some slicers leave out of
    /// the total they write in the file.
    pub in_print: bool,
}

/// The nozzle is lifted when it is this far above where it prints, mm.
pub const HOP_MM: f64 = 0.05;

impl Step {
    /// True when this move ends above the layer in progress. One move cannot
    /// say whether a trip was a hop: the move up into the next layer ends
    /// above the layer it leaves. A trip is judged by the lines at both its
    /// ends, in [`features`].
    #[must_use]
    pub fn hopped(&self) -> bool {
        self.mv.z_mm - self.layer_z_mm > HOP_MM
    }
}

/// What [`walk`] learned about the file as a whole.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Walk {
    /// Object names in order of first appearance.
    pub objects: Vec<String>,
    /// The slicer marked its layers, so layer indices are exact.
    pub layer_markers: bool,
    /// The slicer named its features, so per-feature numbers exist.
    pub annotated: bool,
    /// `G10`/`G11` were used: retraction length lives in the firmware.
    pub firmware_retraction: bool,
    /// Arc commands (`G2`/`G3`) seen.
    pub arcs: usize,
    /// Lines in the program.
    pub lines: usize,
}

/// What [`walk`] reports, in file order.
#[derive(Debug)]
pub enum Event<'a> {
    /// A motion command.
    Step(Step),
    /// Any other command: a runtime tune, a temperature, a fan, a macro call.
    Command {
        /// The parsed command.
        cmd: &'a Command,
        /// Byte offset of its line.
        byte: usize,
    },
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

/// Strip a G-code comment.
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

/// The words of one motion command, without allocating.
#[derive(Debug, Clone, Copy, Default)]
struct Motion {
    /// 0, 1, 2 or 3: the `G` number.
    code: u8,
    x: Option<f64>,
    y: Option<f64>,
    z: Option<f64>,
    e: Option<f64>,
    f: Option<f64>,
    i: Option<f64>,
    j: Option<f64>,
    r: Option<f64>,
}

/// Read `G0`..`G3` and their words. `None` for anything else.
fn parse_motion(body: &str) -> Option<Motion> {
    let mut it = body.split_ascii_whitespace();
    let op = it.next()?;
    let code = match op {
        "G1" | "g1" | "G01" => 1,
        "G0" | "g0" | "G00" => 0,
        "G2" | "g2" | "G02" => 2,
        "G3" | "g3" | "G03" => 3,
        _ => return None,
    };
    let mut m = Motion {
        code,
        ..Motion::default()
    };
    for tok in it {
        let bytes = tok.as_bytes();
        let Some(letter) = bytes.first() else {
            continue;
        };
        let Ok(v) = tok[1..].parse::<f64>() else {
            continue;
        };
        match letter.to_ascii_uppercase() {
            b'X' => m.x = Some(v),
            b'Y' => m.y = Some(v),
            b'Z' => m.z = Some(v),
            b'E' => m.e = Some(v),
            b'F' => m.f = Some(v),
            b'I' => m.i = Some(v),
            b'J' => m.j = Some(v),
            b'R' => m.r = Some(v),
            _ => {}
        }
    }
    Some(m)
}

/// Length of an arc from `(x0, y0)` to `(x1, y1)`.
///
/// `I`/`J` give the centre relative to the start, which is how every slicer
/// writes a fitted arc; `R` is accepted because hand-written macros use it.
fn arc_length(from: (f64, f64), to: (f64, f64), m: &Motion) -> f64 {
    let clockwise = m.code == 2;
    let chord = ((to.0 - from.0).powi(2) + (to.1 - from.1).powi(2)).sqrt();
    if m.i.is_some() || m.j.is_some() {
        let (i, j) = (m.i.unwrap_or(0.0), m.j.unwrap_or(0.0));
        let radius = (i * i + j * j).sqrt();
        if radius < 1e-9 {
            return chord;
        }
        let (cx, cy) = (from.0 + i, from.1 + j);
        let a0 = (from.1 - cy).atan2(from.0 - cx);
        let a1 = (to.1 - cy).atan2(to.0 - cx);
        let mut sweep = if clockwise { a0 - a1 } else { a1 - a0 };
        let turn = std::f64::consts::TAU;
        while sweep <= 1e-12 {
            sweep += turn;
        }
        while sweep > turn + 1e-12 {
            sweep -= turn;
        }
        return radius * sweep;
    }
    if let Some(r) = m.r {
        let radius = r.abs();
        if radius < 1e-9 || chord < 1e-9 {
            return chord;
        }
        let half = (chord / (2.0 * radius)).min(1.0).asin();
        let sweep = if r < 0.0 {
            std::f64::consts::TAU - 2.0 * half
        } else {
            2.0 * half
        };
        return radius * sweep;
    }
    chord
}

/// A layer opens, without markers, when plastic is laid this far above the
/// layer in progress. Smaller than any layer height a printer is asked for.
const NEW_LAYER_MM: f64 = 0.05;

/// The interpreter: modal state plus what the comments have said so far.
struct Machine {
    x: f64,
    y: f64,
    z: f64,
    e: f64,
    feedrate_mm_s: f64,
    relative_e: bool,
    relative_xyz: bool,
    retracted_mm: f64,
    markers: bool,
    layers_marked: usize,
    layer: usize,
    layer_open: bool,
    layer_z: f64,
    /// The current layer's Z was given by a comment, or read off its first
    /// line. Cura marks layers with no `;Z:` at all.
    layer_z_known: bool,
    /// Inside a `CONFIG_BLOCK`: the slicer's settings, as comments.
    in_config: bool,
    feature: Feature,
    object: Option<u16>,
    width_mm: f64,
    done: bool,
    out: Walk,
}

impl Machine {
    fn new(markers: bool) -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            z: 0.0,
            e: 0.0,
            feedrate_mm_s: 20.0,
            relative_e: false,
            relative_xyz: false,
            retracted_mm: 0.0,
            markers,
            layers_marked: 0,
            layer: 0,
            layer_open: false,
            layer_z: 0.0,
            layer_z_known: false,
            in_config: false,
            feature: Feature::Unknown,
            object: None,
            width_mm: 0.0,
            done: false,
            out: Walk {
                layer_markers: markers,
                ..Walk::default()
            },
        }
    }

    /// Give an object name its index, adding it on first sight.
    fn intern(&mut self, raw: &str) -> Option<u16> {
        // The comment form is `Cube.stl id:3 copy 0` and the Klipper form is
        // `Cube.stl_id_3_copy_0`; they name the same object.
        let name: String = raw
            .trim()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        if name.is_empty() {
            return None;
        }
        if let Some(i) = self.out.objects.iter().position(|n| *n == name) {
            return u16::try_from(i).ok();
        }
        if self.out.objects.len() >= usize::from(u16::MAX) {
            return None;
        }
        self.out.objects.push(name);
        u16::try_from(self.out.objects.len() - 1).ok()
    }

    /// A marker line opened the next layer.
    fn mark_layer(&mut self) {
        if !self.markers {
            return;
        }
        self.layers_marked += 1;
        self.layer = self.layers_marked - 1;
        self.layer_open = true;
        self.layer_z_known = false;
    }

    /// Read what a comment line says about the moves that follow it.
    fn annotation(&mut self, line: &str) {
        let text = line[1..].trim_start();
        if let Some(rest) = line
            .strip_prefix(";TYPE:")
            .or_else(|| text.strip_prefix("FEATURE:"))
        {
            self.feature = Feature::parse(rest);
            self.out.annotated = true;
        } else if line.starts_with(";LAYER_CHANGE")
            || text.starts_with("CHANGE_LAYER")
            || line.starts_with(";LAYER:")
        {
            self.mark_layer();
        } else if let Some(rest) = line
            .strip_prefix(";Z:")
            .or_else(|| text.strip_prefix("Z_HEIGHT:"))
        {
            if let Ok(z) = rest.trim().parse::<f64>() {
                if self.markers {
                    self.layer_z = z;
                    self.layer_z_known = true;
                }
            }
        } else if let Some(rest) = line
            .strip_prefix(";WIDTH:")
            .or_else(|| text.strip_prefix("LINE_WIDTH:"))
        {
            if let Ok(w) = rest.trim().parse::<f64>() {
                self.width_mm = w;
            }
        } else if let Some(rest) = text.strip_prefix("printing object ") {
            self.object = self.intern(rest);
        } else if text.starts_with("stop printing object") {
            self.object = None;
        } else if let Some(rest) = line.strip_prefix(";MESH:") {
            self.object = if rest.trim() == "NONMESH" {
                None
            } else {
                self.intern(rest)
            };
        } else if text.starts_with("CONFIG_BLOCK_START") {
            // The slicer's settings, as comments. OrcaSlicer writes them after
            // the program and Bambu Studio before it, so this is skipped over,
            // not taken for the end.
            self.in_config = true;
        } else if text.starts_with("EXECUTABLE_BLOCK_END") {
            // Nothing after this moves the machine.
            self.done = true;
        }
    }

    /// Advance the modal state for a non-motion command.
    fn command(&mut self, cmd: &Command) {
        match cmd.op.as_str() {
            "G90" => self.relative_xyz = false,
            "G91" => self.relative_xyz = true,
            "M82" => self.relative_e = false,
            "M83" => self.relative_e = true,
            "G92" => {
                if let Some(e) = cmd.get('E') {
                    self.e = e;
                }
                if let Some(x) = cmd.get('X') {
                    self.x = x;
                }
                if let Some(y) = cmd.get('Y') {
                    self.y = y;
                }
                if let Some(z) = cmd.get('Z') {
                    self.z = z;
                }
            }
            "EXCLUDE_OBJECT_START" | "EXCLUDE_OBJECT_END" => {
                let name = cmd
                    .raw
                    .split_whitespace()
                    .find_map(|t| t.strip_prefix("NAME=").or_else(|| t.strip_prefix("name=")));
                self.object = match (cmd.op.as_str(), name) {
                    ("EXCLUDE_OBJECT_START", Some(n)) => {
                        let n = n.split(';').next().unwrap_or(n);
                        self.intern(n)
                    }
                    _ => None,
                };
            }
            _ => {}
        }
    }

    /// A firmware retraction: no `E` word, the length lives in the firmware.
    fn firmware_retract(&mut self, pull: bool, byte: usize) -> Step {
        self.out.firmware_retraction = true;
        let before = self.retracted_mm;
        if pull {
            // The length is the firmware's business; any positive amount marks
            // the state, which is all the travel statistics need.
            self.retracted_mm = self.retracted_mm.max(1.0);
        } else {
            self.retracted_mm = 0.0;
        }
        Step {
            mv: Move {
                byte,
                layer: self.layer,
                xy_mm: 0.0,
                e_mm: 0.0,
                feedrate_mm_s: self.feedrate_mm_s,
                z_mm: self.z,
            },
            kind: if pull { Kind::Retract } else { Kind::Unretract },
            from: (self.x, self.y),
            to: (self.x, self.y),
            feature: self.feature,
            object: self.object,
            width_mm: self.width_mm,
            layer_z_mm: self.layer_z,
            retracted_mm: before,
            in_print: self.layer_open,
        }
    }

    /// Apply one motion command and describe what it did.
    fn motion(&mut self, m: &Motion, byte: usize) -> Option<Step> {
        // `F` is modal and often arrives on a line of its own (`G1 F12000`
        // before a run of extrusions). It must take effect even when the line
        // moves nothing, or every following move is timed at the wrong speed
        // and every flow number in the report is wrong with it.
        if let Some(f) = m.f {
            // `F` is mm/min in Marlin, Klipper and every slicer that targets
            // them. Do not "be clever" about units here: a wrong guess quietly
            // rescales every flow number, which is the one thing this crate
            // exists to get right.
            self.feedrate_mm_s = f / 60.0;
        }
        if m.x.is_none() && m.y.is_none() && m.z.is_none() && m.e.is_none() {
            return None;
        }
        if m.code >= 2 {
            self.out.arcs += 1;
        }

        let from = (self.x, self.y);
        let target = |word: Option<f64>, now: f64, relative: bool| match word {
            Some(v) if relative => now + v,
            Some(v) => v,
            None => now,
        };
        let to = (
            target(m.x, self.x, self.relative_xyz),
            target(m.y, self.y, self.relative_xyz),
        );
        let z_to = target(m.z, self.z, self.relative_xyz);
        // `G91` makes `E` relative as well, whatever `M82` said: Klipper reads
        // `E` as relative when either mode is. A start or end macro that
        // retracts under `G91` in an absolute-`E` file is the common case.
        let relative_e = self.relative_e || self.relative_xyz;
        let de = match m.e {
            Some(v) if relative_e => v,
            Some(v) => v - self.e,
            None => 0.0,
        };
        let xy = if m.code >= 2 {
            arc_length(from, to, m)
        } else {
            ((to.0 - from.0).powi(2) + (to.1 - from.1).powi(2)).sqrt()
        };

        self.x = to.0;
        self.y = to.1;
        self.z = z_to;
        if let Some(v) = m.e {
            if relative_e {
                self.e += v;
            } else {
                self.e = v;
            }
        }

        let before = self.retracted_mm;
        let kind = if xy > 1e-9 {
            if de > 0.0 {
                // Pressure is back once plastic is flowing along a line.
                self.retracted_mm = 0.0;
                Kind::Extrude
            } else if de < 0.0 {
                self.retracted_mm -= de;
                Kind::Wipe
            } else {
                Kind::Travel
            }
        } else if de < 0.0 {
            self.retracted_mm -= de;
            Kind::Retract
        } else if de > 0.0 {
            if self.retracted_mm > 1e-9 {
                self.retracted_mm = (self.retracted_mm - de).max(0.0);
                Kind::Unretract
            } else {
                Kind::Prime
            }
        } else {
            Kind::Lift
        };

        if self.markers && kind == Kind::Extrude && !self.layer_z_known {
            // A marker with no Z beside it: the layer is at the height of its
            // first line. Left at the last value, every trip in a Cura file
            // would look lifted.
            self.layer_z = z_to;
            self.layer_z_known = true;
        }
        if !self.markers && kind == Kind::Extrude {
            // No markers: a layer is where plastic is first laid above all the
            // plastic before it. A hop on a travel lays nothing, so it opens
            // nothing; a dive back down (a wipe tower) does not rewind.
            if !self.layer_open {
                self.layer_open = true;
                self.layer_z = z_to;
            } else if z_to > self.layer_z + NEW_LAYER_MM {
                self.layer += 1;
                self.layer_z = z_to;
            }
        }
        Some(Step {
            mv: Move {
                byte,
                layer: self.layer,
                xy_mm: xy,
                e_mm: de,
                feedrate_mm_s: self.feedrate_mm_s,
                z_mm: z_to,
            },
            kind,
            from,
            to,
            feature: self.feature,
            object: self.object,
            width_mm: self.width_mm,
            layer_z_mm: self.layer_z,
            retracted_mm: before,
            in_print: self.layer_open,
        })
    }
}

/// True when the slicer marked where each layer starts.
fn has_layer_markers(program: &str) -> bool {
    [";LAYER_CHANGE", "; CHANGE_LAYER", ";LAYER:"]
        .iter()
        .any(|m| program.starts_with(m) || program.contains(&format!("\n{m}")))
}

/// Read a program once, reporting every command in file order.
///
/// This is the streaming primitive; every analysis in this crate is a fold over
/// it, and new ones should be written that way rather than by buffering moves or
/// by parsing the file again.
pub fn walk<F: FnMut(Event<'_>)>(program: &str, mut f: F) -> Walk {
    let mut st = Machine::new(has_layer_markers(program));
    let mut byte = 0usize;
    let mut lines = 0usize;
    for line in program.split_inclusive('\n') {
        lines += 1;
        let at = byte;
        byte += line.len();
        if st.done {
            continue;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if st.in_config {
            if trimmed
                .strip_prefix(';')
                .is_some_and(|t| t.trim_start().starts_with("CONFIG_BLOCK_END"))
            {
                st.in_config = false;
            }
            continue;
        }
        if trimmed.starts_with(';') {
            st.annotation(trimmed);
            continue;
        }
        let body = strip_comment(trimmed).trim_end();
        if let Some(m) = parse_motion(body) {
            if let Some(step) = st.motion(&m, at) {
                f(Event::Step(step));
            }
            continue;
        }
        let Some(cmd) = parse_line(trimmed) else {
            continue;
        };
        match cmd.op.as_str() {
            "G10" if cmd.args.is_empty() => f(Event::Step(st.firmware_retract(true, at))),
            "G11" => f(Event::Step(st.firmware_retract(false, at))),
            _ => {
                st.command(&cmd);
                f(Event::Command {
                    cmd: &cmd,
                    byte: at,
                });
            }
        }
    }
    st.out.lines = lines;
    st.out
}

/// Walk a G-code program, calling `f` for each [`Move`] with its byte offset.
///
/// The plain view of [`walk`], for analyses that need only the physics.
pub fn moves<F: FnMut(Move)>(program: &str, mut f: F) {
    walk(program, |ev| {
        if let Event::Step(step) = ev {
            // A firmware retraction has no `E` word, so it is not a `Move`.
            if step.mv.xy_mm > 0.0 || step.mv.e_mm != 0.0 || step.kind == Kind::Lift {
                f(step.mv);
            }
        }
    });
}

/// True for the commands that change the machine without moving it.
#[must_use]
pub fn is_runtime_command(op: &str) -> bool {
    op.starts_with("SET_")
        || matches!(
            op,
            "M104" | "M106" | "M107" | "M109" | "M140" | "M190" | "M220" | "M221" | "M204" | "G4"
        )
}

/// Extract the `SET_*` / temperature / fan commands that matter, in order.
///
/// Klipper runtime commands change the machine state without touching the file,
/// so a print's real parameters are the union of the slicer's output and these.
#[must_use]
pub fn firmware_commands(program: &str) -> Vec<Command> {
    let mut out = Vec::new();
    walk(program, |ev| {
        if let Event::Command { cmd, .. } = ev {
            if is_runtime_command(&cmd.op) {
                out.push(cmd.clone());
            }
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps(program: &str) -> Vec<Step> {
        let mut out = Vec::new();
        walk(program, |ev| {
            if let Event::Step(s) = ev {
                out.push(s);
            }
        });
        out
    }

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
    fn a_feedrate_on_its_own_line_still_sets_the_speed() {
        // OrcaSlicer writes `G1 F12000` and then a run of moves with no `F`.
        // Ignoring that line times the run at whatever speed came before it —
        // here a 30 mm/s retraction — and the flow comes out seven times low.
        let prog = "M83\nG1 E-1 F1800\nG1 E1 F1800\nG1 F12000\nG1 X20 E1\n";
        let s = steps(prog);
        let line = s.last().unwrap();
        assert_eq!(line.kind, Kind::Extrude);
        assert!(
            (line.mv.feedrate_mm_s - 200.0).abs() < 1e-9,
            "{}",
            line.mv.feedrate_mm_s
        );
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
        let prog = "G90\nM83\nG1 Z0.2 F600\nG1 X10 E1\nG1 Z0.4\nG1 X20 E1\nG1 X30 E1\nG1 Z0.2\nG1 X40 E1\n";
        let mut layers = Vec::new();
        moves(prog, |m| layers.push(m.layer));
        // Descending back to Z 0.2 (a wipe tower, a travel dive) must not rewind.
        // The lift to 0.4 belongs to the layer it leaves: nothing is laid there
        // until the next line is.
        assert_eq!(layers, vec![0, 0, 0, 1, 1, 1, 1]);
    }

    #[test]
    fn a_hop_on_a_travel_is_not_a_layer() {
        // Lift, travel, drop, print — on one layer. Counting every rise in Z
        // turned an 80-layer print into 14,950 "layers".
        let prog = "M83\nG1 Z0.2 F600\nG1 X10 E1\nG1 Z0.6\nG1 X50\nG1 Z0.2\nG1 X60 E1\n";
        let s = steps(prog);
        assert!(s.iter().all(|s| s.mv.layer == 0), "{s:?}");
        assert!(s[3].hopped(), "the travel is in the air");
        assert!(!s[5].hopped());
    }

    #[test]
    fn layer_markers_win_over_z() {
        let prog = "M83\n;LAYER_CHANGE\n;Z:0.2\nG1 Z0.2 F600\nG1 X10 E1\nG1 Z0.6\nG1 X50\n;LAYER_CHANGE\n;Z:0.4\nG1 Z0.4\nG1 X60 E1\n";
        let s = steps(prog);
        let layers: Vec<usize> = s.iter().map(|s| s.mv.layer).collect();
        assert_eq!(layers, vec![0, 0, 0, 0, 1, 1]);
        assert!((s[5].layer_z_mm - 0.4).abs() < 1e-9);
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

    #[test]
    fn pushing_filament_back_is_not_printing_it() {
        let prog = "M83\nG1 X10 E1 F600\nG1 E-1.2 F1800\nG1 X50 F6000\nG1 E1.2 F1800\nG1 X60 E1 F600\nG1 E2\n";
        let kinds: Vec<Kind> = steps(prog).iter().map(|s| s.kind).collect();
        assert_eq!(
            kinds,
            vec![
                Kind::Extrude,
                Kind::Retract,
                Kind::Travel,
                Kind::Unretract,
                Kind::Extrude,
                Kind::Prime
            ]
        );
        let s = steps(prog);
        assert!(
            (s[2].retracted_mm - 1.2).abs() < 1e-9,
            "the travel is retracted"
        );
        assert!(s[4].retracted_mm.abs() < 1e-9);
    }

    #[test]
    fn a_wipe_keeps_retracting_while_it_moves() {
        let prog = "M83\nG1 X10 E1 F600\nG1 E-1.0 F1800\nG1 X9 E-0.2 F6000\nG1 X50 F6000\n";
        let s = steps(prog);
        assert_eq!(s[2].kind, Kind::Wipe);
        assert!((s[3].retracted_mm - 1.2).abs() < 1e-9);
    }

    #[test]
    fn arcs_are_measured_along_the_arc() {
        // A quarter circle of radius 10: 15.708 mm, not the 14.142 mm chord.
        let prog = "G90\nM83\nG1 X10 Y0 F600\nG3 X0 Y10 I-10 J0 E1\nG2 X10 Y0 R10 E1\n";
        let s = steps(prog);
        assert!((s[1].mv.xy_mm - 15.708).abs() < 1e-3, "{}", s[1].mv.xy_mm);
        assert!((s[2].mv.xy_mm - 15.708).abs() < 1e-3, "{}", s[2].mv.xy_mm);
        assert_eq!(s[2].to, (10.0, 0.0), "the position follows the arc");
        let w = walk(prog, |_| {});
        assert_eq!(w.arcs, 2);
    }

    #[test]
    fn the_slicer_comments_travel_with_each_move() {
        let prog = "M83\n;LAYER_CHANGE\n;Z:0.2\n; printing object Cube.stl id:3 copy 0\nEXCLUDE_OBJECT_START NAME=Cube.stl_id_3_copy_0\n;TYPE:Outer wall\n;WIDTH:0.69\nG1 X10 E1 F600\nEXCLUDE_OBJECT_END NAME=Cube.stl_id_3_copy_0\n; stop printing object Cube.stl id:3 copy 0\nG1 X50\n";
        let mut seen = Vec::new();
        let w = walk(prog, |ev| {
            if let Event::Step(s) = ev {
                seen.push(s);
            }
        });
        assert_eq!(w.objects, vec!["Cube.stl_id_3_copy_0".to_string()]);
        assert!(w.annotated && w.layer_markers);
        assert_eq!(seen[0].feature, Feature::OuterWall);
        assert_eq!(seen[0].object, Some(0));
        assert!((seen[0].width_mm - 0.69).abs() < 1e-9);
        assert_eq!(seen[1].object, None, "the travel belongs to no object");
    }

    #[test]
    fn firmware_retraction_is_seen_without_an_e_word() {
        let prog = "M83\nG1 X10 E1 F600\nG10\nG1 X50\nG11\nG1 X60 E1\n";
        let s = steps(prog);
        assert_eq!(s[1].kind, Kind::Retract);
        assert!(s[2].retracted_mm > 0.0);
        assert_eq!(s[3].kind, Kind::Unretract);
        let w = walk(prog, |_| {});
        assert!(w.firmware_retraction);
    }

    #[test]
    fn a_settings_block_before_the_program_is_skipped_not_taken_for_the_end() {
        // Bambu Studio writes its settings between the header and the motion.
        let prog = "; HEADER_BLOCK_START\n; HEADER_BLOCK_END\n; CONFIG_BLOCK_START\n; layer_height = 0.2\nG1 X999\n; CONFIG_BLOCK_END\n; EXECUTABLE_BLOCK_START\nG1 X10 F600\nG1 X20\n; EXECUTABLE_BLOCK_END\n";
        let s = steps(prog);
        assert_eq!(s.len(), 2, "{s:?}");
        assert!((s[1].to.0 - 20.0).abs() < 1e-9);
    }

    #[test]
    fn g91_makes_e_relative_in_an_absolute_e_file() {
        // An end macro: retract under G91, back to G90, one more line.
        let prog = "M82\nG92 E0\nG1 X10 E100 F600\nG91\nG1 E-2 F1800\nG90\nG1 X20 E100.5 F600\n";
        let s = steps(prog);
        assert_eq!(s[1].kind, Kind::Retract);
        assert!((s[1].mv.e_mm + 2.0).abs() < 1e-9, "{:?}", s[1].mv);
        assert!((s[2].mv.e_mm - 2.5).abs() < 1e-9, "{:?}", s[2].mv);
    }

    #[test]
    fn a_layer_marked_without_z_takes_the_height_of_its_first_line() {
        // Cura: `;LAYER:` and no `;Z:`.
        let prog =
            ";LAYER:0\nM83\nG0 X0 Y0 Z0.2 F6000\nG1 X10 E1 F600\nG0 X40 F6000\nG1 X50 E1 F600\n";
        let s = steps(prog);
        let trip = s
            .iter()
            .find(|x| x.kind == Kind::Travel && x.from.0 > 5.0)
            .unwrap();
        assert!((trip.layer_z_mm - 0.2).abs() < 1e-9);
        assert!(!trip.hopped(), "a trip on the layer is not a hop");
    }

    #[test]
    fn the_start_gcode_is_not_in_the_print() {
        let prog = "M83\nG1 X60 E6 F1200\n;LAYER_CHANGE\n;Z:0.2\nG1 X0 E5 F1800\n";
        let s = steps(prog);
        assert!(!s[0].in_print, "the purge comes before the first layer");
        assert!(s[1].in_print);
    }

    #[test]
    fn nothing_after_the_program_is_read_as_motion() {
        let prog = "G1 X10 F600\n; EXECUTABLE_BLOCK_END\n\n; CONFIG_BLOCK_START\n; machine_start_gcode = G1 X999\nG1 X20\n";
        assert_eq!(steps(prog).len(), 1);
    }
}
