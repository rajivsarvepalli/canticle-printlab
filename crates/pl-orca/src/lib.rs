//! The OrcaSlicer vocabulary: every setting the model is *allowed to name*.
//!
//! This is the load-bearing constraint of the whole service. Ask a model "what
//! should I change?" and it will invent settings, mis-name real ones, or hand
//! back "tune your pressure advance" with no address. Ask it to choose from this
//! catalog, and the answer is machine-checkable: a change whose key is not here
//! is dropped and reported as dropped, rather than quietly trusted.
//!
//! Four things each entry pins down that a model cannot be trusted with:
//!
//! 1. **The real key** (`pressure_advance`) — what OrcaSlicer writes into the
//!    profile and into the settings block at the end of a sliced file, so a
//!    change list is diffable and the value in force can be read back.
//! 2. **The click path** (`Filament settings > Filament > Flow ratio and
//!    Pressure Advance > Pressure advance`) — page, group and field as the
//!    settings tabs are built in OrcaSlicer's `Tab.cpp`. Names differ between
//!    the config key, the UI label, and the Klipper concept; conflating them is
//!    most of the confusion in printed advice.
//! 3. **Whether Klipper can already move it at runtime** ([`Setting::tunable`]).
//!    If yes, the recommendation can be *tested this print* with a
//!    `SET_PRESSURE_ADVANCE`-style script instead of paying for a re-slice,
//!    which is what makes the closed loop cheap.
//! 4. **What it is set to now**, read from the file ([`Setting::current`]).
//!
//! The catalog obeys its own rule. Every key here is one OrcaSlicer writes, or
//! is marked [`Scope::External`]; `the_catalog_names_only_settings_that_exist`
//! holds it to a list of real keys.
//!
//! Bounds are the "sane envelope", not the slicer's: they exist so a model
//! suggesting `flow_ratio = 2.0` is clamped and flagged instead of printing a
//! brick of plastic.

use pl_moonraker::Tunable;
use serde::{Deserialize, Serialize};

/// Which of OrcaSlicer's three editing contexts a setting lives in. This decides
/// what the user has to open, and whether the change is per-filament (so it
/// follows the spool) or per-print (so it follows the model).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Scope {
    /// Filament settings — travels with the material. Temperatures, flow ratio,
    /// volumetric limit, pressure advance, cooling.
    Filament,
    /// Process — travels with the print. Widths, speeds, walls, infill,
    /// supports, seams.
    Process,
    /// Printer settings — the machine. Retraction, motion limits.
    Machine,
    /// The plate itself: where the parts sit. Done with the mouse on the
    /// Prepare tab, and kept in no profile.
    Plate,
    /// Not editable in OrcaSlicer at all: a Klipper `[printer]` concept, or a
    /// physical fact. Rendered as advice with a location instead of a field.
    External,
}

impl Scope {
    /// The settings tab, as OrcaSlicer titles it.
    #[must_use]
    pub fn pane(self) -> &'static str {
        match self {
            Self::Filament => "Filament settings",
            Self::Process => "Process",
            Self::Machine => "Printer settings",
            Self::Plate => "Prepare tab",
            Self::External => "printer.cfg / hardware",
        }
    }

    /// How to get to that tab from the Prepare screen.
    #[must_use]
    pub fn how_to_open(self) -> &'static str {
        match self {
            Self::Filament => "the edit icon beside the filament, on the Prepare tab",
            Self::Process => "the Process panel on the Prepare tab, with Advanced switched on",
            Self::Machine => "the edit icon beside the printer, on the Prepare tab",
            Self::Plate => "the 3D view on the Prepare tab",
            Self::External => "outside the slicer",
        }
    }

    /// One-line explanation of the scope, reused in the rendered change list.
    #[must_use]
    pub fn blurb(self) -> &'static str {
        match self {
            Self::Filament => "per-filament: the fix follows this spool to any printer",
            Self::Process => "per-print: the fix follows this model, not the material",
            Self::Machine => "per-printer: affects every print on this machine",
            Self::Plate => "per-plate: where the parts sit, not a value in a profile",
            Self::External => "outside the slicer: Klipper config or the machine itself",
        }
    }
}

/// The direction a fix should move, so "lower it" is never ambiguous.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    /// No opinion, the number is the suggestion.
    Any,
    /// Smaller.
    Down,
    /// Larger.
    Up,
    /// Both bounds of a bracket are being tightened.
    Both,
}

impl std::fmt::Display for Direction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Any => "set",
            Self::Down => "decrease",
            Self::Up => "increase",
            Self::Both => "tighten",
        };
        f.write_str(s)
    }
}

/// A setting's value as a file was sliced with it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Current {
    /// As a person would read it: `280`, `110% (0.66 mm)`, `lightning`, `off`.
    pub text: String,
    /// The same as a number in the catalog's unit, when it is one.
    pub number: Option<f64>,
}

/// One editable thing, as the model must reference it.
///
/// Serialize only: the catalog is code, not input. What arrives *from* a model is
/// owned and validated — see `pl_diagnose::Suggestion`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Setting {
    /// OrcaSlicer config key, verbatim from the profile. What the model quotes.
    pub key: &'static str,
    /// What the setting is, in words that stand on their own.
    pub label: &'static str,
    /// The field's own caption in the UI, where it is shorter than the label:
    /// the speed page calls it `Outer wall`. Empty when they are the same.
    pub field: &'static str,
    /// Which tab.
    pub scope: Scope,
    /// Page and group inside the tab, e.g. `Speed > Other layers speed`.
    pub group: &'static str,
    /// Unit for the number, `""` for enums/booleans.
    pub unit: &'static str,
    /// Lowest value worth considering on a hobby machine, and the clamp.
    pub min: f64,
    /// Highest value worth considering, and the clamp.
    pub max: f64,
    /// Step a human would actually use, for rendering a sensible suggestion.
    pub step: f64,
    /// Whether the field takes a number at all. `false` means the suggestion is
    /// an option name or on/off, which validation must not treat as a float.
    pub numeric: bool,
    /// Enumeration values, when not numeric. Empty otherwise.
    pub options: &'static [&'static str],
    /// The one sentence that matters: what happens when this is wrong.
    pub when: &'static str,
    /// If Klipper can move this while printing, the runtime knob it corresponds
    /// to — and therefore a test that costs no re-slice.
    pub tunable: Option<Tunable>,
}

/// The two values an on/off setting takes.
const ON_OFF: &[&str] = &["off", "on"];

impl Setting {
    /// `tab > page > group > field`, the whole click path as one string.
    #[must_use]
    pub fn path(&self) -> String {
        let field = if self.field.is_empty() {
            self.label
        } else {
            self.field
        };
        if self.group.is_empty() {
            format!("{} > {}", self.scope.pane(), field)
        } else {
            format!("{} > {} > {}", self.scope.pane(), self.group, field)
        }
    }

    /// Whether `value` is inside the sane envelope.
    #[must_use]
    pub fn contains(&self, value: f64) -> bool {
        value.is_finite() && value >= self.min && value <= self.max
    }

    /// Clamp into the envelope, reporting whether that changed anything. A
    /// suggestion outside the bounds is not silently coerced into a lie: the
    /// caller renders "clamped from X" so the human sees the model reaching.
    #[must_use]
    pub fn clamp(&self, value: f64) -> (f64, bool) {
        if !value.is_finite() {
            return (self.min, true);
        }
        let c = value.clamp(self.min, self.max);
        let changed = (c - value).abs() > f64::EPSILON;
        (c, changed)
    }

    /// Round a suggestion to the step, so the UI shows `0.0425` and not
    /// `0.04249999999`.
    #[must_use]
    pub fn quantize(&self, value: f64) -> f64 {
        if self.step <= 0.0 || !value.is_finite() {
            return value;
        }
        // Rounding to the step and then to its decimals keeps 0.1 + 0.2 out
        // of the answer.
        let stepped = (value / self.step).round() * self.step;
        (stepped * 1e6).round() / 1e6
    }

    /// Whether a runtime script can test this without re-slicing.
    #[must_use]
    pub fn runtime_testable(&self) -> bool {
        self.tunable.is_some_and(|t| t.sweepable_in_one_print())
    }

    /// The Klipper line that would test this value now, when one exists.
    #[must_use]
    pub fn runtime_script(&self, value: f64) -> Option<String> {
        let t = self.tunable?;
        // The catalog speaks OrcaSlicer's units; Klipper's fan takes a fraction.
        let v = if t == Tunable::Fan && self.unit == "%" {
            value / 100.0
        } else {
            value
        };
        Some(t.script(v))
    }

    /// What the runtime line changes besides this setting, when it is blunter
    /// than the setting it stands in for. A test that moves two things has to
    /// say so, or it teaches the wrong lesson about one of them.
    #[must_use]
    pub fn runtime_note(&self) -> Option<&'static str> {
        match (self.key, self.tunable?) {
            ("outer_wall_speed" | "travel_speed", Tunable::Velocity) => {
                Some("this caps every move at that speed, not only this one")
            }
            ("outer_wall_acceleration", Tunable::Accel) => {
                Some("this limits every move's acceleration, not only the outer wall's")
            }
            _ => None,
        }
    }

    /// The option this setting calls `want`, tolerant of how people and models
    /// write one: case, spacing and punctuation are ignored, and an on/off
    /// setting accepts `true`, `1`, `enabled` and their opposites.
    #[must_use]
    pub fn option_named(&self, want: &str) -> Option<&'static str> {
        let squash = |s: &str| -> String {
            s.chars()
                .filter(|c| c.is_ascii_alphanumeric())
                .map(|c| c.to_ascii_lowercase())
                .collect()
        };
        let w = squash(want);
        if w.is_empty() {
            return None;
        }
        if let Some(o) = self.options.iter().find(|o| squash(o) == w) {
            return Some(o);
        }
        if self.options == ON_OFF {
            return match w.as_str() {
                "true" | "1" | "yes" | "enabled" | "enable" => Some("on"),
                "false" | "0" | "no" | "disabled" | "disable" => Some("off"),
                _ => None,
            };
        }
        None
    }

    /// The config key that holds this setting in a sliced file.
    ///
    /// The same as [`Setting::key`] for all but the bed temperature, which
    /// OrcaSlicer keeps once per plate type; the plate the file was sliced for
    /// decides which one is in force.
    #[must_use]
    pub fn config_key(&self, get: &dyn Fn(&str) -> Option<String>) -> Option<String> {
        if matches!(self.scope, Scope::External | Scope::Plate) {
            return None;
        }
        if self.key != "bed_temperature" {
            return Some(self.key.to_string());
        }
        let plate = get("curr_bed_type")
            .unwrap_or_default()
            .to_ascii_lowercase();
        let key = if plate.contains("supertack") {
            "supertack_plate_temp"
        } else if plate.contains("textured") && plate.contains("cool") {
            "textured_cool_plate_temp"
        } else if plate.contains("textured") {
            "textured_plate_temp"
        } else if plate.contains("cool") {
            "cool_plate_temp"
        } else if plate.contains("engineering") {
            "eng_plate_temp"
        } else {
            "hot_plate_temp"
        };
        Some(key.to_string())
    }

    /// What this setting was when the file was sliced.
    ///
    /// `get` looks a key up in the settings block a slicer appends to its
    /// output. `None` when the file does not say — which is an answer, and the
    /// honest one: a "now" value nobody read is a guess.
    #[must_use]
    pub fn current(&self, get: &dyn Fn(&str) -> Option<String>) -> Option<Current> {
        let key = self.config_key(get)?;
        let raw = get(&key)?;
        // Multi-extruder profiles write one value per extruder.
        let first = raw.split([',', ';']).next()?.trim().trim_matches('"');
        if first.is_empty() || first == "nil" {
            return None;
        }
        if !self.numeric {
            let text = if self.options == ON_OFF {
                match first {
                    "1" | "true" => "on",
                    "0" | "false" => "off",
                    other => other,
                }
            } else {
                first
            };
            return Some(Current {
                text: text.to_string(),
                number: None,
            });
        }
        if let Some(pct) = first.strip_suffix('%') {
            let pct: f64 = pct.trim().parse().ok()?;
            if self.unit == "%" {
                return Some(Current {
                    text: trim_number(pct),
                    number: Some(pct),
                });
            }
            // A width as a share of the nozzle.
            if self.unit == "mm" && self.key.ends_with("line_width") {
                let nozzle = get("nozzle_diameter").and_then(|n| {
                    n.split(',')
                        .next()
                        .and_then(|v| v.trim().parse::<f64>().ok())
                });
                return Some(match nozzle {
                    Some(n) => {
                        let mm = (pct / 100.0 * n * 1e3).round() / 1e3;
                        Current {
                            text: format!("{}% ({} mm)", trim_number(pct), trim_number(mm)),
                            number: Some(mm),
                        }
                    }
                    None => Current {
                        text: format!("{}%", trim_number(pct)),
                        number: None,
                    },
                });
            }
            // A speed as a share of another speed: true, but not a number here.
            return Some(Current {
                text: format!("{}%", trim_number(pct)),
                number: None,
            });
        }
        let v: f64 = first.parse().ok()?;
        if v == 0.0 && self.key.ends_with("line_width") {
            return Some(Current {
                text: "auto".to_string(),
                number: None,
            });
        }
        Some(Current {
            text: trim_number(v),
            number: Some(v),
        })
    }
}

/// A value with its unit, the way a person writes it: `280 °C`, `15%`,
/// `lightning`. Text that is not a bare number already says what it is
/// (`110% (0.66 mm)`, `auto`), so it is left alone.
#[must_use]
pub fn with_unit(text: &str, unit: &str) -> String {
    if unit.is_empty() || text.trim().parse::<f64>().is_err() {
        text.to_string()
    } else if unit == "layers" && text.trim() == "1" {
        "1 layer".to_string()
    } else if unit == "%" {
        format!("{text}%")
    } else {
        format!("{text} {unit}")
    }
}

/// A number the way a settings field shows it: no trailing zeros.
fn trim_number(v: f64) -> String {
    let s = format!("{v:.4}");
    let s = s.trim_end_matches('0').trim_end_matches('.');
    if s.is_empty() || s == "-" {
        "0".to_string()
    } else {
        s.to_string()
    }
}

/// A numeric setting with sane bounds and its Klipper counterpart, the common case.
///
/// Ten arguments is a lot for a function and small for a settings record; it is
/// a data constructor, not logic, so the lint is opted out rather than the
/// fields being crammed into a struct literal at every call site.
#[allow(clippy::too_many_arguments)]
const fn num(
    key: &'static str,
    label: &'static str,
    scope: Scope,
    group: &'static str,
    unit: &'static str,
    min: f64,
    max: f64,
    step: f64,
    when: &'static str,
    tunable: Option<Tunable>,
) -> Setting {
    Setting {
        key,
        label,
        field: "",
        scope,
        group,
        unit,
        min,
        max,
        step,
        numeric: true,
        options: &[],
        when,
        tunable,
    }
}

/// A choice-valued setting (enum or boolean).
const fn choice(
    key: &'static str,
    label: &'static str,
    scope: Scope,
    group: &'static str,
    options: &'static [&'static str],
    when: &'static str,
) -> Setting {
    Setting {
        key,
        label,
        field: "",
        scope,
        group,
        unit: "",
        min: 0.0,
        max: 0.0,
        step: 0.0,
        numeric: false,
        options,
        when,
        tunable: None,
    }
}

impl Setting {
    /// Name the field as the UI captions it, where that differs from the label.
    const fn field(mut self, caption: &'static str) -> Self {
        self.field = caption;
        self
    }
}

/// Every setting a diagnosis may recommend, in dialog order.
///
/// Kept to what a *photo and a feature table* can actually justify. Infill
/// pattern, wall generator, wall crossing and print sequence are here because
/// the file now yields numbers that justify them — lines laid over nothing,
/// gap-fill pieces, wall crossings, metres of travel between parts. Support
/// style and everything cosmetic stay out: a model recommending those is
/// guessing about a defect it cannot see.
#[must_use]
pub fn catalog() -> Vec<Setting> {
    use Scope::*;
    vec![
        // ---- Extrusion: the number that *is* the amount of plastic ----------
        num(
            "filament_flow_ratio",
            "Flow ratio",
            Filament,
            "Filament > Flow ratio and Pressure Advance",
            "",
            0.70,
            1.30,
            0.005,
            "Every wall scales with it. Below nominal: gaps, weak layers, visible under-extrusion. Above: bulging corners, fused-over details, holes closed up.",
            None,
        ),
        num(
            "filament_max_volumetric_speed",
            "Max volumetric speed",
            Filament,
            "Filament > Volumetric speed limitation",
            "mm³/s",
            1.0,
            80.0,
            0.5,
            "The hotend's melt limit. OrcaSlicer throttles speed to stay under it; set it too high and it limits nothing, so the file asks for whatever the speeds work out to — the classic 'fine for an hour, then awful' signature.",
            None,
        ),
        num(
            "pressure_advance",
            "Pressure advance",
            Filament,
            "Filament > Flow ratio and Pressure Advance",
            "s",
            0.0,
            2.0,
            0.001,
            "Corner overshoot, pinch-in on outer walls, blobs where a line starts, stops or brakes. Measured per filament and temperature; a value carried over from another spool is a guess.",
            Some(Tunable::PressureAdvance),
        ),
        num(
            "nozzle_temperature",
            "Nozzle temperature",
            Filament,
            "Filament > Print temperature",
            "°C",
            150.0,
            320.0,
            1.0,
            "Layer bonding, stringing, ooze, heat creep. Raise for bonding and flow; lower for strings, blobs, bridges, overhangs and fine detail.",
            Some(Tunable::ExtruderTemp),
        )
        .field("Other layers"),
        num(
            "nozzle_temperature_initial_layer",
            "Nozzle temperature (first layer)",
            Filament,
            "Filament > Print temperature",
            "°C",
            150.0,
            330.0,
            1.0,
            "First-layer adhesion only; the rest of the print keeps the normal setpoint.",
            None,
        )
        .field("First layer"),
        num(
            "bed_temperature",
            "Bed temperature",
            Filament,
            "Filament > Bed temperature",
            "°C",
            20.0,
            120.0,
            1.0,
            "First-layer sticking and warping. Higher is not better past the material's glass transition — too hot and a PETG first layer goes soft and lifts when it cools. One field per plate type; the one for the plate in use.",
            Some(Tunable::BedTemp),
        )
        .field("Other layers"),
        // ---- Cooling: the most under-used lever ----------------------------
        num(
            "fan_min_speed",
            "Min fan speed",
            Filament,
            "Cooling > Part cooling fan > Min fan speed threshold",
            "%",
            0.0,
            100.0,
            5.0,
            "The floor for everything after the first layers. Low on PETG and ASA (they want warmth to bond), high on PLA after layer 3.",
            Some(Tunable::Fan),
        )
        .field("Fan speed"),
        num(
            "fan_max_speed",
            "Max fan speed",
            Filament,
            "Cooling > Part cooling fan > Max fan speed threshold",
            "%",
            0.0,
            100.0,
            5.0,
            "Curing overhangs and bridges, and warping from uneven cooling — 100% on a big PLA wall can pull a corner off the bed.",
            Some(Tunable::Fan),
        )
        .field("Fan speed"),
        num(
            "slow_down_layer_time",
            "Minimum layer time",
            Filament,
            "Cooling > Part cooling fan > Max fan speed threshold",
            "s",
            0.0,
            60.0,
            1.0,
            "Layers quicker than this are slowed so they can set before the next lands. Soft, blobby small features and rounded tips respond here, not to flow.",
            None,
        )
        .field("Layer time"),
        num(
            "close_fan_the_first_x_layers",
            "No cooling for the first layers",
            Filament,
            "Cooling > Cooling for specific layer",
            "layers",
            0.0,
            20.0,
            1.0,
            "Keeps the first layers hot so they fuse to the bed. First-layer warping and corner lift respond here.",
            None,
        )
        .field("No cooling for the first"),
        num(
            "overhang_fan_speed",
            "Overhang and bridge fan speed",
            Filament,
            "Cooling > Part cooling fan",
            "%",
            0.0,
            100.0,
            5.0,
            "Cools overhangs and external bridges so they hold their shape instead of drooping.",
            None,
        )
        .field("Overhangs and external bridges fan speed"),
        // ---- Retraction: strings, blobs, and the holes left behind ----------
        num(
            "retraction_length",
            "Retraction length",
            Machine,
            "Extruder > Retraction",
            "mm",
            0.0,
            15.0,
            0.05,
            "Too little: strings and zits between features. Too much: under-extrusion after travels, and a hole where the next line starts. Not the lever when travels were already retracted in full and strung anyway.",
            Some(Tunable::RetractionLength),
        )
        .field("Length"),
        num(
            "retraction_speed",
            "Retraction speed",
            Machine,
            "Extruder > Retraction",
            "mm/s",
            1.0,
            120.0,
            1.0,
            "Yanking too fast stalls a Bowden extruder and grinds filament; too slow leaves molten ooze on the travel.",
            Some(Tunable::RetractionSpeed),
        ),
        num(
            "retraction_minimum_travel",
            "Retraction travel threshold",
            Machine,
            "Extruder > Retraction",
            "mm",
            0.0,
            50.0,
            0.5,
            "Travels shorter than this do not retract. Lower it to stop strings between nearby islands, at the cost of more retraction cycles.",
            None,
        )
        .field("Travel distance threshold"),
        num(
            "z_hop",
            "Z-hop height",
            Machine,
            "Extruder > Z-Hop",
            "mm",
            0.0,
            2.0,
            0.02,
            "Lift on travel. Nonzero stops the nozzle dragging across what it just printed; it does not stop ooze falling from a lifted nozzle.",
            None,
        ),
        choice(
            "wipe",
            "Wipe while retracting",
            Machine,
            "Extruder > Retraction",
            ON_OFF,
            "Drag the tip across the line just printed while retracting, to leave the ooze there — fewer zits, occasionally a visible scrape.",
        ),
        // ---- Geometry: what a line actually looks like ----------------------
        num(
            "line_width",
            "Line width",
            Process,
            "Quality > Line width",
            "mm",
            0.1,
            2.0,
            0.01,
            "Nominal line width. Wider lines are more dimensionally honest and less prone to under-extrusion; narrower keeps detail. Measured line width is the primary evidence for any flow claim.",
            None,
        )
        .field("Default"),
        num(
            "initial_layer_line_width",
            "Line width (first layer)",
            Process,
            "Quality > Line width",
            "mm",
            0.1,
            2.5,
            0.01,
            "Squish on the first layer. Wider + slower is the answer to a first layer that will not stick, before it is a bed-temperature problem.",
            None,
        )
        .field("First layer"),
        num(
            "initial_layer_print_height",
            "First layer height",
            Process,
            "Quality > Layer height",
            "mm",
            0.08,
            1.0,
            0.01,
            "A thicker first layer forgives a slightly-high Z offset and gives a better squish; a thinner one shows detail but demands a perfect first layer.",
            None,
        ),
        num(
            "layer_height",
            "Layer height",
            Process,
            "Quality > Layer height",
            "mm",
            0.04,
            0.6,
            0.01,
            "Resolution versus time. Above ~80% of the nozzle width the extruder cannot lay the line honestly, and the artifact looks under-extruded even at correct flow.",
            None,
        ),
        num(
            "xy_contour_compensation",
            "X-Y contour compensation",
            Process,
            "Quality > Precision",
            "mm",
            -0.5,
            0.5,
            0.01,
            "Grows or shrinks the outline of the part. The blunt instrument for a consistent dimensional error; use `xy_hole_compensation` instead if only holes are wrong.",
            None,
        ),
        num(
            "xy_hole_compensation",
            "X-Y hole compensation",
            Process,
            "Quality > Precision",
            "mm",
            -0.5,
            0.5,
            0.01,
            "Holes only. If external dimensions are right but pins will not fit, this is the fix — pinch-in shrinks holes, not the outline.",
            None,
        ),
        num(
            "elefant_foot_compensation",
            "Elephant foot compensation",
            Process,
            "Quality > Precision",
            "mm",
            0.0,
            0.6,
            0.01,
            "The flare at the bottom of a part from a hot bed. Compensate geometry, or fix the actual cause: too-high bed temperature or too little first-layer cooling.",
            None,
        ),
        num(
            "fuzzy_skin_thickness",
            "Fuzzy skin thickness",
            Process,
            "Others > Fuzzy skin",
            "mm",
            0.0,
            1.0,
            0.02,
            "Deliberate surface noise; hides seam lines and layer streaks on cosmetic parts. Zero unless you want it.",
            None,
        ),
        // ---- Walls: strength, and how many chances to be right --------------
        num(
            "wall_loops",
            "Wall loops",
            Process,
            "Strength > Walls",
            "",
            1.0,
            12.0,
            1.0,
            "More walls make dimension and strength far less dependent on any one wall being perfect, at the cost of print time.",
            None,
        ),
        choice(
            "wall_generator",
            "Wall generator",
            Process,
            "Quality > Wall generator",
            &["classic", "arachne"],
            "Classic lays fixed-width walls and fills what is left with short gap-fill pieces; Arachne varies the width instead. Hundreds of gap-fill pieces under 2 mm in the file are Classic not fitting the part.",
        ),
        choice(
            "wall_sequence",
            "Walls printing order",
            Process,
            "Quality > Walls and surfaces",
            &[
                "inner wall/outer wall",
                "outer wall/inner wall",
                "inner-outer-inner wall",
            ],
            "Inner first lets the outer wall lean on something and hides its start; outer first holds dimensions and overhangs worse.",
        ),
        choice(
            "reduce_crossing_wall",
            "Avoid crossing walls",
            Process,
            "Quality > Walls and surfaces",
            ON_OFF,
            "Routes travel around walls instead of over them. Every crossing of an outer wall is a chance to leave a string or a blob on a face you look at.",
        ),
        num(
            "top_shell_layers",
            "Top shell layers",
            Process,
            "Strength > Top/bottom shells",
            "",
            0.0,
            20.0,
            1.0,
            "A pillowy top with visible infill below is too few of these, not too little flow.",
            None,
        ),
        num(
            "bottom_shell_layers",
            "Bottom shell layers",
            Process,
            "Strength > Top/bottom shells",
            "",
            0.0,
            20.0,
            1.0,
            "Bottom-surface blowouts and first-layer scarring usually want one more of these.",
            None,
        ),
        num(
            "top_solid_infill_flow_ratio",
            "Top surface flow ratio",
            Process,
            "Quality > Walls and surfaces",
            "",
            0.60,
            1.30,
            0.01,
            "Top-only flow. Set it when the top skin is wrong and the walls are measurably right — otherwise fix `filament_flow_ratio` and change one thing.",
            None,
        ),
        num(
            "sparse_infill_flow_ratio",
            "Sparse infill flow ratio",
            Process,
            "Quality > Walls and surfaces",
            "",
            0.60,
            1.30,
            0.01,
            "Infill-only flow, for when infill looks starved but walls measure correct. Shown once `Set other flow ratios` is on.",
            None,
        ),
        num(
            "internal_solid_infill_flow_ratio",
            "Internal solid infill flow ratio",
            Process,
            "Quality > Walls and surfaces",
            "",
            0.60,
            1.30,
            0.01,
            "Solid infill buried between walls. Getting this wrong shows up as a hollow knock, never on the surface. Shown once `Set other flow ratios` is on.",
            None,
        ),
        num(
            "outer_wall_flow_ratio",
            "Outer wall flow ratio",
            Process,
            "Quality > Walls and surfaces",
            "",
            0.60,
            1.30,
            0.01,
            "The visible wall only. The right knob when dimensions are off but surfaces look correct. Shown once `Set other flow ratios` is on.",
            None,
        ),
        num(
            "sparse_infill_density",
            "Sparse infill density",
            Process,
            "Strength > Infill",
            "%",
            0.0,
            100.0,
            1.0,
            "Stiffness and how much support the top skin has. Bump it before reaching for flow when tops are sagging.",
            None,
        ),
        choice(
            "sparse_infill_pattern",
            "Sparse infill pattern",
            Process,
            "Strength > Infill",
            &[
                "gyroid",
                "grid",
                "cubic",
                "adaptivecubic",
                "honeycomb",
                "3dhoneycomb",
                "triangles",
                "tri-hexagon",
                "rectilinear",
                "line",
                "crosshatch",
                "supportcubic",
                "lightning",
                "concentric",
            ],
            "What the layers above rest on. Lightning and support-cubic put plastic only under what they think needs it; when the file shows solid lines laid over nothing, a pattern that fills the part is the fix.",
        ),
        choice(
            "seam_position",
            "Seam position",
            Process,
            "Quality > Seam",
            &["nearest", "aligned", "aligned_back", "back", "random"],
            "Where each perimeter loop starts and ends. `aligned` puts the scars on one line; `back` hides them; `random` scatters them into a texture.",
        ),
        choice(
            "part_placement",
            "Where the parts sit",
            Plate,
            "The plate",
            &["side by side", "spread out"],
            "Parts in the corners of the bed mean a trip across it on every layer, and the nozzle oozes on each. Side by side, a trip is one part wide. Not a profile setting: drag the parts together, or use Arrange.",
        ),
        choice(
            "print_sequence",
            "Print sequence",
            Process,
            "Others > Special mode",
            &["by layer", "by object"],
            "By layer visits every part on every layer, so parts far apart mean a long oozing trip per layer; by object finishes one part before starting the next, if the toolhead clears what is already printed.",
        ),
        // ---- Speed and acceleration: where the machine's limits show up ----
        num(
            "outer_wall_speed",
            "Outer wall speed",
            Process,
            "Speed > Other layers speed",
            "mm/s",
            5.0,
            400.0,
            1.0,
            "The surface people judge you on. Ringing, corner chatter and under-extrusion on visible faces all respond here first.",
            Some(Tunable::Velocity),
        )
        .field("Outer wall"),
        num(
            "inner_wall_speed",
            "Inner wall speed",
            Process,
            "Speed > Other layers speed",
            "mm/s",
            5.0,
            500.0,
            1.0,
            "Nobody sees it, so it can be fast — but a fast inner wall beside a slow outer one is where under-extrusion actually starts.",
            None,
        )
        .field("Inner wall"),
        num(
            "sparse_infill_speed",
            "Sparse infill speed",
            Process,
            "Speed > Other layers speed",
            "mm/s",
            5.0,
            500.0,
            1.0,
            "Usually the fastest thing in the print and so the first to hit the melt limit.",
            None,
        )
        .field("Sparse infill"),
        num(
            "internal_solid_infill_speed",
            "Internal solid infill speed",
            Process,
            "Speed > Other layers speed",
            "mm/s",
            5.0,
            500.0,
            1.0,
            "The layers under a top surface. Laid fast over a sparse pattern they sag between its lines and the top skin shows it.",
            None,
        )
        .field("Internal solid infill"),
        num(
            "gap_infill_speed",
            "Gap infill speed",
            Process,
            "Speed > Other layers speed",
            "mm/s",
            5.0,
            300.0,
            1.0,
            "Gap fill is short and its width varies, so its flow swings further than any wall's at the same speed.",
            None,
        )
        .field("Gap infill"),
        num(
            "top_surface_speed",
            "Top surface speed",
            Process,
            "Speed > Other layers speed",
            "mm/s",
            5.0,
            300.0,
            1.0,
            "Slow it for a smoother, denser top. The cheapest cosmetic upgrade available.",
            None,
        )
        .field("Top surface"),
        num(
            "bridge_speed",
            "Bridge speed",
            Process,
            "Speed > Overhang speed",
            "mm/s",
            5.0,
            200.0,
            1.0,
            "Sagging bridges want *less* flow and *more* fan, plus a slower speed so the filament has time to cool into shape. Faster stretches them into ropes.",
            None,
        )
        .field("Bridge: External"),
        num(
            "internal_bridge_speed",
            "Internal bridge speed",
            Process,
            "Speed > Overhang speed",
            "mm/s",
            5.0,
            200.0,
            1.0,
            "Bridges inside the part, which nobody cools and so nobody believes will work. The longer the span the file shows, the slower this has to be.",
            None,
        )
        .field("Bridge: Internal"),
        num(
            "travel_speed",
            "Travel speed",
            Process,
            "Speed > Travel speed",
            "mm/s",
            10.0,
            600.0,
            10.0,
            "Faster travels mean less time to ooze (fewer strings) and more chance of a layer shift from the acceleration shock.",
            Some(Tunable::Velocity),
        )
        .field("Travel"),
        num(
            "initial_layer_speed",
            "First layer speed",
            Process,
            "Speed > First layer speed",
            "mm/s",
            5.0,
            120.0,
            1.0,
            "Adhesion is a squish-and-time problem. Half of all 'won't stick' reports are fixed here before any temperature change.",
            None,
        )
        .field("First layer"),
        num(
            "default_acceleration",
            "Acceleration",
            Process,
            "Speed > Acceleration",
            "mm/s²",
            100.0,
            40000.0,
            100.0,
            "Ringing and ghosting scale with it; so does corner overshoot at fixed pressure advance. The single biggest lever on surface echo.",
            Some(Tunable::Accel),
        )
        .field("Normal printing"),
        num(
            "outer_wall_acceleration",
            "Outer wall acceleration",
            Process,
            "Speed > Acceleration",
            "mm/s²",
            100.0,
            40000.0,
            100.0,
            "Cut this and leave the rest alone: ringing disappears from visible faces while the hidden walls keep their speed.",
            Some(Tunable::Accel),
        )
        .field("Outer wall"),
        num(
            "initial_layer_acceleration",
            "First layer acceleration",
            Process,
            "Speed > Acceleration",
            "mm/s²",
            50.0,
            10000.0,
            50.0,
            "Low enough that nothing can knock the first layer off the bed.",
            None,
        )
        .field("First layer"),
        num(
            "accel_to_decel_factor",
            "accel_to_decel",
            Process,
            "Speed > Acceleration",
            "%",
            1.0,
            100.0,
            5.0,
            "Klipper's cornering model: the share of acceleration a move may still be carrying when it has to start braking. It rescales printed accelerations, which is how 'I set 3000 and it feels like 1500' happens.",
            None,
        ),
        num(
            "default_jerk",
            "Jerk",
            Process,
            "Speed > Jerk(XY)",
            "mm/s",
            0.0,
            40.0,
            0.5,
            "OrcaSlicer's name for what Klipper calls `square_corner_velocity`. Too high and the toolhead loses steps at corners: a layer shift with a very specific look.",
            Some(Tunable::SquareCornerVelocity),
        )
        .field("Default"),
        num(
            "machine_max_speed_x",
            "Maximum speed",
            Machine,
            "Motion ability > Speed limitation",
            "mm/s",
            10.0,
            1000.0,
            10.0,
            "The ceiling OrcaSlicer clips every printed speed against. If a speed setting seems ignored, look here before looking at the slicer's numbers.",
            Some(Tunable::Velocity),
        )
        .field("Maximum speed X"),
        num(
            "machine_max_acceleration_extruding",
            "Maximum acceleration",
            Machine,
            "Motion ability > Acceleration limitation",
            "mm/s²",
            100.0,
            100000.0,
            100.0,
            "The same clipping as the speed ceiling, for accelerations.",
            Some(Tunable::Accel),
        )
        .field("Maximum acceleration for extruding"),
        // ---- Bed and first layer: where every print is won or lost ---------
        num(
            "z_offset",
            "Z offset (probe)",
            External,
            "Klipper [probe] / saved Z",
            "mm",
            -2.0,
            2.0,
            0.005,
            "Not an OrcaSlicer field. Too low: the nozzle drags, ridges on the first layer, eventual grind and under-extrusion. Too high: nothing sticks.",
            None,
        ),
        num(
            "brim_width",
            "Brim width",
            Process,
            "Others > Brim",
            "mm",
            0.0,
            50.0,
            1.0,
            "Anchoring against warping. Also the fix for a part that keeps lifting one corner at layer 40.",
            None,
        ),
        choice(
            "brim_type",
            "Brim type",
            Process,
            "Others > Brim",
            &[
                "auto_brim",
                "brim_ears",
                "outer_only",
                "inner_only",
                "outer_and_inner",
                "no_brim",
            ],
            "`outer_only` fights warping, `inner_only` fights curling on a small footprint, `brim_ears` (mouse ears) anchors corners without the removal work.",
        ),
        num(
            "support_object_xy_distance",
            "Support/object XY distance",
            Process,
            "Support > Advanced",
            "mm",
            0.0,
            3.0,
            0.05,
            "Too close and supports fuse to the surface; too far and they cannot hold a tip. Also the reason a 'rough underside' comes back after every flow change.",
            None,
        ),
        num(
            "support_threshold_angle",
            "Support threshold angle",
            Process,
            "Support > Support",
            "°",
            10.0,
            89.0,
            1.0,
            "How shallow an overhang must get before it gets support. Raise it to stop drooping on long shallow ramps.",
            None,
        )
        .field("Threshold angle"),
        // ---- Machine truths the slicer cannot fix --------------------------
        num(
            "input_shaper",
            "Input shaper (X/Y)",
            External,
            "Klipper [input_shaper]",
            "Hz",
            1.0,
            250.0,
            1.0,
            "Ringing that survives every acceleration reduction is a shaper problem, not a slicer problem: `SHAPER_CALIBRATE` or a ring tower.",
            None,
        ),
        num(
            "belt_tension_hz",
            "Belt tension",
            External,
            "Klipper [force_move] / by ear",
            "Hz",
            20.0,
            80.0,
            1.0,
            "A slack belt gives ringing on one axis only, and directional surface waviness that follows the axis, not the geometry.",
            None,
        ),
        num(
            "filament_moisture_hours_dry",
            "Hours since dried",
            External,
            "Filament storage",
            "h",
            0.0,
            999.0,
            1.0,
            "Not a slicer setting at all, and the answer to most 'fine yesterday, fizzy today' reports. Nylon, PETG, ASA and TPU are not optional here.",
            None,
        ),
    ]
}

/// Look up by config key, case-insensitively and tolerant of the aliases models
/// and people actually type. A miss is a real finding to report, so it returns
/// `None` rather than a plausible guess.
#[must_use]
pub fn find(key: &str) -> Option<Setting> {
    let want = key.trim().to_ascii_lowercase().replace([' ', '-'], "_");
    let alias = alias(&want);
    catalog()
        .into_iter()
        .find(|s| s.key == want || s.key == alias || s.label.eq_ignore_ascii_case(key.trim()))
}

/// Names that keep showing up for the same real setting: what models type, what
/// other slicers call it, and what this catalog itself called it before its
/// keys were checked against OrcaSlicer's.
fn alias(want: &str) -> String {
    match want {
        "flow" | "flow_ratio" | "filament_flow" => "filament_flow_ratio",
        "pressure_advance_v" | "pa" => "pressure_advance",
        "max_volumetric_speed" | "volumetric_speed" | "melt_flow_ceiling" => {
            "filament_max_volumetric_speed"
        }
        "nozzle_temp" | "hotend_temp" | "nozzle_temperature_print" => "nozzle_temperature",
        "bed_temp"
        | "hot_plate_temp"
        | "textured_plate_temp"
        | "cool_plate_temp"
        | "eng_plate_temp" => "bed_temperature",
        "retract_length" | "retraction_distance" => "retraction_length",
        "retract_speed" | "retraction_retract_speed" => "retraction_speed",
        "accel" | "acceleration" | "default_accel" => "default_acceleration",
        "outer_wall_accel" => "outer_wall_acceleration",
        "jerk" | "square_corner_velocity" => "default_jerk",
        "travel_speed_retract" => "travel_speed",
        "part_cooling" | "fan_speed" | "part_fan" => "fan_max_speed",
        "cooling_fan_min" => "fan_min_speed",
        "min_layer_time" | "layer_time" => "slow_down_layer_time",
        "brim" | "brim_enabled" => "brim_width",
        "walls_num" | "wall_count" | "perimeters" | "number_of_perimeters" => "wall_loops",
        "wall_order" => "wall_sequence",
        "perimeter_generator" => "wall_generator",
        "avoid_crossing_walls" | "avoid_crossing_wall" | "avoid_crossing_perimeters" => {
            "reduce_crossing_wall"
        }
        "placement" | "arrangement" | "part_arrangement" | "object_placement"
        | "plate_arrangement" => "part_placement",
        "infill_pattern" | "fill_pattern" => "sparse_infill_pattern",
        "infill_density" | "fill_density" => "sparse_infill_density",
        "infill_speed" => "sparse_infill_speed",
        "solid_infill_speed" => "internal_solid_infill_speed",
        "gap_fill_speed" => "gap_infill_speed",
        "top_layers" => "top_shell_layers",
        "first_layer_height" | "layer_height_first" | "initial_layer_height" => {
            "initial_layer_print_height"
        }
        "first_layer_speed" => "initial_layer_speed",
        "first_layer_line_width" => "initial_layer_line_width",
        "horizontal_expansion" => "xy_contour_compensation",
        "hole_size_compensation" | "hole_compensation" | "hole_size" => "xy_hole_compensation",
        "elefant_foot" | "elephant_foot_compensation" => "elefant_foot_compensation",
        "top_surface_flow_ratio" => "top_solid_infill_flow_ratio",
        "wall_x/y_flow_ratio" => "outer_wall_flow_ratio",
        "machine_max_velocity" => "machine_max_speed_x",
        "machine_max_acceleration" => "machine_max_acceleration_extruding",
        "z_hop_height" => "z_hop",
        "wipe_enabled" => "wipe",
        _ => want,
    }
    .to_string()
}

/// The keys a cause is *plausibly* about, used to tell the model which part of
/// the catalog is in play without dumping all of it into the prompt.
#[must_use]
pub fn keys_for(scope: Scope) -> Vec<&'static str> {
    catalog()
        .into_iter()
        .filter(|s| s.scope == scope)
        .map(|s| s.key)
        .collect()
}

/// Render the catalog as the compact table a prompt is built from.
///
/// One line per setting: key, unit, bounds, and the failure it explains. This is
/// the "few kilobytes of derived quantities, not the file" rule applied to the
/// other side of the problem — the model gets the *vocabulary* it may use, and
/// nothing else to pad the context with.
#[must_use]
pub fn prompt_table() -> String {
    let mut out = String::new();
    for s in catalog() {
        if s.numeric {
            out.push_str(&format!(
                "{key}\t{unit}\tmin={min} max={max}\t{suggested}\t{when}\n",
                key = s.key,
                unit = if s.unit.is_empty() { "-" } else { s.unit },
                min = s.min,
                max = s.max,
                suggested = s.scope.pane(),
                when = s.when,
            ));
        } else {
            out.push_str(&format!(
                "{key}\t{options}\t{suggested}\t{when}\n",
                key = s.key,
                options = s.options.join("|"),
                suggested = s.scope.pane(),
                when = s.when,
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Keys OrcaSlicer 2.5 writes into the settings block of a sliced file,
    /// for every catalog entry it could write. Checked against a real file; a
    /// key that is not on this list has no business in the catalog.
    const ORCA_KEYS: &[&str] = &[
        "accel_to_decel_factor",
        "bottom_shell_layers",
        "brim_type",
        "brim_width",
        "close_fan_the_first_x_layers",
        "default_acceleration",
        "default_jerk",
        "elefant_foot_compensation",
        "fan_max_speed",
        "fan_min_speed",
        "filament_flow_ratio",
        "filament_max_volumetric_speed",
        "fuzzy_skin_thickness",
        "gap_infill_speed",
        "hot_plate_temp",
        "initial_layer_acceleration",
        "initial_layer_line_width",
        "initial_layer_print_height",
        "initial_layer_speed",
        "inner_wall_speed",
        "internal_bridge_speed",
        "internal_solid_infill_flow_ratio",
        "internal_solid_infill_speed",
        "layer_height",
        "line_width",
        "machine_max_acceleration_extruding",
        "machine_max_speed_x",
        "nozzle_temperature",
        "nozzle_temperature_initial_layer",
        "outer_wall_acceleration",
        "outer_wall_flow_ratio",
        "outer_wall_speed",
        "overhang_fan_speed",
        "pressure_advance",
        "print_sequence",
        "reduce_crossing_wall",
        "retraction_length",
        "retraction_minimum_travel",
        "retraction_speed",
        "seam_position",
        "slow_down_layer_time",
        "sparse_infill_density",
        "sparse_infill_flow_ratio",
        "sparse_infill_pattern",
        "sparse_infill_speed",
        "support_object_xy_distance",
        "support_threshold_angle",
        "top_shell_layers",
        "top_solid_infill_flow_ratio",
        "top_surface_speed",
        "travel_speed",
        "bridge_speed",
        "wall_generator",
        "wall_loops",
        "wall_sequence",
        "wipe",
        "xy_contour_compensation",
        "xy_hole_compensation",
        "z_hop",
    ];

    fn settings(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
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
    fn the_catalog_is_unique_and_sane() {
        let c = catalog();
        assert!(c.len() > 30, "expected a real catalog, got {}", c.len());
        let mut keys: Vec<&str> = c.iter().map(|s| s.key).collect();
        keys.sort_unstable();
        let before = keys.len();
        keys.dedup();
        assert_eq!(before, keys.len(), "duplicate config keys in the catalog");
        for s in &c {
            assert!(s.min < s.max || !s.numeric, "{}: min >= max", s.key);
            assert!(!s.label.is_empty(), "{}: no UI label", s.key);
            assert!(
                !s.when.contains('\n'),
                "{}: keep the hint to one line",
                s.key
            );
            if s.numeric {
                assert!(s.step > 0.0, "{}: numeric without a step", s.key);
            } else {
                assert!(!s.options.is_empty(), "{}: choice with no options", s.key);
            }
        }
    }

    #[test]
    fn the_catalog_names_only_settings_that_exist() {
        // The rule the model is held to, applied to the catalog itself.
        let none = settings(&[]);
        for s in catalog() {
            match s.config_key(&none) {
                Some(key) => assert!(
                    ORCA_KEYS.contains(&key.as_str()),
                    "{} resolves to {key:?}, which OrcaSlicer does not write",
                    s.key
                ),
                None => assert!(
                    matches!(s.scope, Scope::External | Scope::Plate),
                    "{} has no key",
                    s.key
                ),
            }
        }
    }

    #[test]
    fn aliases_land_on_real_settings() {
        for (name, key) in [
            ("flow", "filament_flow_ratio"),
            ("flow_ratio", "filament_flow_ratio"),
            ("pa", "pressure_advance"),
            ("jerk", "default_jerk"),
            ("square_corner_velocity", "default_jerk"),
            ("melt_flow_ceiling", "filament_max_volumetric_speed"),
            ("perimeters", "wall_loops"),
            ("part_cooling", "fan_max_speed"),
            ("bed_temp", "bed_temperature"),
            ("brim", "brim_width"),
            ("elefant_foot", "elefant_foot_compensation"),
            ("avoid crossing walls", "reduce_crossing_wall"),
            ("infill_pattern", "sparse_infill_pattern"),
            // What this catalog called them before its keys were checked.
            ("walls_num", "wall_loops"),
            ("wall_order", "wall_sequence"),
            ("first_layer_height", "initial_layer_print_height"),
            ("first_layer_speed", "initial_layer_speed"),
            ("hole_size_compensation", "xy_hole_compensation"),
            ("horizontal_expansion", "xy_contour_compensation"),
            ("top_surface_flow_ratio", "top_solid_infill_flow_ratio"),
            ("machine_max_velocity", "machine_max_speed_x"),
        ] {
            let s = find(name).unwrap_or_else(|| panic!("{name} did not resolve"));
            assert_eq!(s.key, key, "{name}");
        }
        assert_eq!(find("  Flow_Ratio ").unwrap().key, "filament_flow_ratio");
        assert_eq!(find("Flow ratio").unwrap().key, "filament_flow_ratio");
        assert!(find("infinite_speed_knob").is_none());
        // Other settings, not other names for these: a shell thickness in mm
        // is not a layer count, and the speed back in is not the speed out.
        for other in [
            "top_shell_thickness",
            "deretract_speed",
            "deretraction_speed",
            "minimum_cruise_ratio",
        ] {
            assert!(
                find(other).is_none(),
                "{other} must not land on a catalog key"
            );
        }
        assert!(
            find("wall_0_inset").is_none(),
            "an invented setting stays invented"
        );
    }

    #[test]
    fn out_of_envelope_suggestions_are_clamped_and_admitted() {
        let s = find("filament_flow_ratio").unwrap();
        assert_eq!(s.clamp(1.02), (1.02, false));
        assert_eq!(s.clamp(2.5), (1.3, true), "a 250% flow request is refused");
        assert_eq!(s.clamp(f64::NAN), (0.7, true));
        assert!((s.quantize(1.0226) - 1.025).abs() < 1e-9);
        assert!(!s.contains(9.0));
        assert_eq!(find("pressure_advance").unwrap().quantize(0.0153), 0.015);
    }

    #[test]
    fn runtime_testable_settings_name_the_klipper_line() {
        let pa = find("pressure_advance").unwrap();
        assert!(pa.runtime_testable());
        assert_eq!(
            pa.runtime_script(0.045).unwrap(),
            "SET_PRESSURE_ADVANCE ADVANCE=0.0450"
        );
        // A width change is a re-slice, full stop.
        assert!(!find("line_width").unwrap().runtime_testable());
        assert_eq!(find("line_width").unwrap().runtime_script(0.5), None);
    }

    #[test]
    fn a_runtime_line_is_in_klippers_units_and_never_a_different_knob() {
        // 60% is `M106 S153`, not a speed of 60 on a fan that does not exist.
        assert_eq!(
            find("fan_max_speed").unwrap().runtime_script(60.0).unwrap(),
            "M106 S153"
        );
        // A Z offset once came with `M104 S0`: the hotend switched off.
        assert_eq!(find("z_offset").unwrap().runtime_script(0.05), None);
        // A cap on every move is said to be one.
        let wall = find("outer_wall_speed").unwrap();
        assert_eq!(
            wall.runtime_script(100.0).unwrap(),
            "SET_VELOCITY_LIMIT VELOCITY=100.0"
        );
        assert!(wall.runtime_note().unwrap().contains("every move"));
        assert_eq!(find("pressure_advance").unwrap().runtime_note(), None);
    }

    #[test]
    fn every_path_is_where_the_setting_is() {
        // Tab, page, group and caption as OrcaSlicer's Tab.cpp builds them.
        for (key, path) in [
            (
                "outer_wall_speed",
                "Process > Speed > Other layers speed > Outer wall",
            ),
            (
                "pressure_advance",
                "Filament settings > Filament > Flow ratio and Pressure Advance > Pressure advance",
            ),
            (
                "filament_max_volumetric_speed",
                "Filament settings > Filament > Volumetric speed limitation > Max volumetric speed",
            ),
            (
                "nozzle_temperature",
                "Filament settings > Filament > Print temperature > Other layers",
            ),
            (
                "retraction_length",
                "Printer settings > Extruder > Retraction > Length",
            ),
            (
                "reduce_crossing_wall",
                "Process > Quality > Walls and surfaces > Avoid crossing walls",
            ),
            (
                "sparse_infill_pattern",
                "Process > Strength > Infill > Sparse infill pattern",
            ),
            (
                "wall_generator",
                "Process > Quality > Wall generator > Wall generator",
            ),
            (
                "fan_min_speed",
                "Filament settings > Cooling > Part cooling fan > Min fan speed threshold > Fan speed",
            ),
        ] {
            assert_eq!(find(key).unwrap().path(), path, "{key}");
        }
        assert!(find("z_offset").unwrap().path().contains("printer.cfg"));
    }

    #[test]
    fn the_value_in_force_is_read_from_the_file() {
        let file = settings(&[
            ("nozzle_temperature", "280"),
            ("filament_max_volumetric_speed", "65"),
            ("sparse_infill_density", "15%"),
            ("sparse_infill_pattern", "lightning"),
            ("wall_generator", "classic"),
            ("reduce_crossing_wall", "0"),
            ("wipe", "1"),
            ("line_width", "110%"),
            ("nozzle_diameter", "0.6"),
            ("internal_bridge_speed", "150%"),
            ("filament_flow_ratio", "0.926"),
            ("curr_bed_type", "High Temp Plate"),
            ("hot_plate_temp", "100"),
            ("textured_plate_temp", "90"),
            ("pressure_advance", "0.015"),
        ]);
        let now = |key: &str| find(key).unwrap().current(&file);
        assert_eq!(now("nozzle_temperature").unwrap().number, Some(280.0));
        assert_eq!(now("nozzle_temperature").unwrap().text, "280");
        assert_eq!(now("sparse_infill_density").unwrap().text, "15");
        assert_eq!(now("sparse_infill_pattern").unwrap().text, "lightning");
        assert_eq!(now("reduce_crossing_wall").unwrap().text, "off");
        assert_eq!(now("wipe").unwrap().text, "on");
        let width = now("line_width").unwrap();
        assert_eq!(width.text, "110% (0.66 mm)");
        assert_eq!(width.number, Some(0.66));
        let bridge = now("internal_bridge_speed").unwrap();
        assert_eq!((bridge.text.as_str(), bridge.number), ("150%", None));
        assert_eq!(now("filament_flow_ratio").unwrap().text, "0.926");
        assert_eq!(now("pressure_advance").unwrap().text, "0.015");
        assert_eq!(
            now("bed_temperature").unwrap().number,
            Some(100.0),
            "the plate the file was sliced for"
        );
        assert_eq!(with_unit(&width.text, "mm"), "110% (0.66 mm)", "said once");
        assert_eq!(with_unit("280", "°C"), "280 °C");
        assert_eq!(with_unit("15", "%"), "15%");
        assert_eq!(with_unit("lightning", ""), "lightning");
        assert_eq!(now("layer_height"), None, "not in this file: no guess");
        assert_eq!(now("z_offset"), None, "not a slicer setting");
        let textured = settings(&[
            ("curr_bed_type", "Textured PEI Plate"),
            ("hot_plate_temp", "100"),
            ("textured_plate_temp", "90"),
        ]);
        assert_eq!(
            find("bed_temperature")
                .unwrap()
                .current(&textured)
                .unwrap()
                .number,
            Some(90.0)
        );
    }

    #[test]
    fn options_are_matched_the_way_people_write_them() {
        let seq = find("wall_sequence").unwrap();
        assert_eq!(
            seq.option_named("Inner Wall / Outer Wall"),
            Some("inner wall/outer wall")
        );
        assert_eq!(seq.option_named("sideways"), None);
        let infill = find("sparse_infill_pattern").unwrap();
        assert_eq!(infill.option_named("Gyroid"), Some("gyroid"));
        assert_eq!(infill.option_named("adaptive cubic"), Some("adaptivecubic"));
        assert_eq!(infill.option_named("tri_hexagon"), Some("tri-hexagon"));
        let avoid = find("reduce_crossing_wall").unwrap();
        assert_eq!(avoid.option_named("true"), Some("on"));
        assert_eq!(avoid.option_named("Enabled"), Some("on"));
        assert_eq!(avoid.option_named("0"), Some("off"));
        assert_eq!(avoid.option_named("maybe"), None);
        assert_eq!(infill.option_named("true"), None, "only for on/off");
    }

    #[test]
    fn the_prompt_table_is_a_few_kilobytes_not_a_manual() {
        let t = prompt_table();
        assert!(t.lines().count() >= 30);
        assert!(t.len() < 24_000, "prompt budget: {} bytes", t.len());
        assert!(t.contains("filament_max_volumetric_speed"));
        assert!(t.contains("gyroid|grid"), "choices are listed");
        assert!(
            !t.contains("SET_"),
            "runtime scripts belong in the change list, not the vocabulary"
        );
    }

    #[test]
    fn scope_partition_is_not_suggestions() {
        // A filament-only key must not appear in the process list.
        assert!(!keys_for(Scope::Process).contains(&"filament_flow_ratio"));
        assert!(keys_for(Scope::Filament).contains(&"pressure_advance"));
        assert!(keys_for(Scope::Filament).contains(&"fan_max_speed"));
        assert!(keys_for(Scope::Machine).contains(&"retraction_length"));
        assert!(keys_for(Scope::External).contains(&"input_shaper"));
    }
}
