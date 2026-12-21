//! The OrcaSlicer vocabulary: every setting the model is *allowed to name*.
//!
//! This is the load-bearing constraint of the whole service. Ask a model "what
//! should I change?" and it will invent settings, mis-name real ones, or hand
//! back "tune your pressure advance" with no address. Ask it to choose from this
//! catalog, and the answer is machine-checkable: a change whose key is not here
//! is dropped and reported as dropped, rather than quietly trusted.
//!
//! Three things each entry pins down that a model cannot be trusted with:
//!
//! 1. **The real key** (`pressure_advance`) — what OrcaSlicer writes into the
//!    project/filament JSON, so a change list is diffable and scriptable.
//! 2. **The UI path** (`Filament > Settings > Pressure advance`) — where a human
//!    clicks. Names differ between the .ini key, the English UI label, and the
//!    Klipper concept; conflating them is most of the confusion in printed
//!    advice.
//! 3. **Whether Klipper can already move it at runtime** ([`Setting::tunable`]).
//!    If yes, the recommendation can be *tested this print* with a
//!    `SET_PRESSURE_ADVANCE`-style script instead of paying for a re-slice,
//!    which is what makes the closed loop cheap.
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
    /// Filament dialog — travels with the material. Temperatures, flow ratio,
    /// volumetric limit, retraction, pressure advance.
    Filament,
    /// Process dialog — travels with the print. Widths, speeds, walls, cooling,
    /// supports, seams.
    Process,
    /// Printer/Machine dialog, including the Klipper reconciliation block.
    Machine,
    /// Not editable in OrcaSlicer at all: a Klipper `[printer]` concept, or a
    /// physical fact. Rendered as advice with a location instead of a field.
    External,
}

impl Scope {
    /// Where to click, in the order OrcaSlicer shows things.
    #[must_use]
    pub fn pane(self) -> &'static str {
        match self {
            Self::Filament => "Prepare > Filament > Settings",
            Self::Process => "Prepare > Process",
            Self::Machine => "Prepare > Printer > Machine > (advanced)",
            Self::External => "printer.cfg / hardware",
        }
    }

    /// One-line explanation of the scope, reused in the rendered change list.
    #[must_use]
    pub fn blurb(self) -> &'static str {
        match self {
            Self::Filament => "per-filament: the fix follows this spool to any printer",
            Self::Process => "per-print: the fix follows this model, not the material",
            Self::Machine => "per-printer: affects every print on this machine",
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

/// One editable thing, as the model must reference it.
///
/// Serialize only: the catalog is code, not input. What arrives *from* a model is
/// owned and validated — see `pl_diagnose::Suggestion`.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Setting {
    /// OrcaSlicer config key, verbatim from the ini/json. What the model quotes.
    pub key: &'static str,
    /// The label OrcaSlicer shows.
    pub label: &'static str,
    /// Which dialog, so the path is `pane > group`.
    pub scope: Scope,
    /// Group inside the dialog, e.g. "Speed > Overhanging speed".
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

impl Setting {
    /// `pane > group > label`, the whole click path as one string.
    #[must_use]
    pub fn path(&self) -> String {
        if self.group.is_empty() {
            format!("{} > {}", self.scope.pane(), self.label)
        } else {
            format!("{} > {} > {}", self.scope.pane(), self.group, self.label)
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
        (value / self.step).round() * self.step
    }

    /// Whether a runtime script can test this without re-slicing.
    #[must_use]
    pub fn runtime_testable(&self) -> bool {
        self.tunable.is_some_and(|t| t.sweepable_in_one_print())
    }

    /// The Klipper line that would test this value now, when one exists.
    #[must_use]
    pub fn runtime_script(&self, value: f64) -> Option<String> {
        self.tunable.map(|t| t.script(value))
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

/// Every setting a diagnosis may recommend, in dialog order.
///
/// Kept to what a *photo and a feature table* can actually justify. Notably
/// absent: infill pattern, support style, and everything cosmetic — a vision
/// model recommending those is guessing about a defect it cannot see.
#[must_use]
pub fn catalog() -> Vec<Setting> {
    use Scope::*;
    vec![
        // ---- Extrusion: the number that *is* the amount of plastic ----------
        num(
            "filament_flow_ratio",
            "Flow ratio",
            Filament,
            "Settings",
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
            "Settings",
            "mm³/s",
            1.0,
            40.0,
            0.5,
            "The hotend's melt limit. OrcaSlicer throttles speed to stay under it; set it too high and the extruder skips mid-print — the classic 'fine for an hour, then awful' signature.",
            None,
        ),
        num(
            "pressure_advance",
            "Pressure advance",
            Filament,
            "Settings",
            "s",
            0.0,
            2.0,
            0.005,
            "Corner overshoot, pinch-in on outer walls, blobs at feature ends. The Orca linear `pressure_advance` field, not `pressure_advance_v2`.",
            Some(Tunable::PressureAdvance),
        ),
        num(
            "nozzle_temperature",
            "Nozzle temperature",
            Filament,
            "Settings",
            "°C",
            150.0,
            320.0,
            1.0,
            "Layer bonding, stringing, heat creep. Raise for bonding and flow; lower for bridges, overhangs and fine detail.",
            Some(Tunable::ExtruderTemp),
        ),
        num(
            "nozzle_temperature_initial_layer",
            "Nozzle temperature (initial layer)",
            Filament,
            "Settings",
            "°C",
            150.0,
            330.0,
            1.0,
            "First-layer adhesion only; the rest of the print keeps the normal setpoint.",
            None,
        ),
        num(
            "bed_temperature",
            "Bed temperature",
            Filament,
            "Settings",
            "°C",
            20.0,
            120.0,
            1.0,
            "First-layer sticking and warping. Higher is not better past the material's glass transition — too hot and a PETG first layer goes soft and lifts when it cools.",
            Some(Tunable::BedTemp),
        ),
        // ---- Retraction: strings, blobs, and the holes left behind ----------
        num(
            "retraction_length",
            "Retraction length",
            Filament,
            "Retraction options",
            "mm",
            0.0,
            15.0,
            0.05,
            "Too little: strings and zits between features. Too much: under-extrusion after travels, and a hole where the next line starts.",
            Some(Tunable::RetractionLength),
        ),
        num(
            "retraction_speed",
            "Retraction speed",
            Filament,
            "Retraction options",
            "mm/s",
            1.0,
            120.0,
            1.0,
            "Yanking too fast stalls a Bowden extruder and grinds filament; too slow leaves molten ooze on the travel.",
            Some(Tunable::RetractionSpeed),
        ),
        num(
            "retraction_minimum_travel",
            "Minimum retraction travel",
            Filament,
            "Retraction options",
            "mm",
            0.0,
            50.0,
            0.5,
            "Travels shorter than this do not retract. Lower it to stop strings between nearby islands, at the cost of more retraction cycles.",
            None,
        ),
        num(
            "z_hop",
            "Z hop when retracting",
            Filament,
            "Retraction options",
            "mm",
            0.0,
            2.0,
            0.02,
            "Lift on travel. Nonzero stops the nozzle drizzling across the top of what it just printed and dragging through walls.",
            None,
        ),
        choice(
            "wipe",
            "Wipe",
            Filament,
            "Retraction options",
            &["off", "on"],
            "Drag the tip across the infill before travelling to scrape molten plastic off it — fewer zits, occasionally a visible scrape.",
        ),
        // ---- Geometry: what a line actually looks like ----------------------
        num(
            "line_width",
            "Width",
            Process,
            "Quality > Lines",
            "mm",
            0.1,
            2.0,
            0.01,
            "Nominal line width. Wider lines are more dimensionally honest and less prone to under-extrusion; narrower keeps detail. Measured line width is the primary evidence for any flow claim.",
            None,
        ),
        num(
            "initial_layer_line_width",
            "Initial width",
            Process,
            "Quality > Initial layer",
            "mm",
            0.1,
            2.5,
            0.01,
            "Squish on the first layer. Wider + slower is the answer to a first layer that will not stick, before it is a bed-temperature problem.",
            None,
        ),
        num(
            "first_layer_height",
            "Height (initial layer)",
            Process,
            "Quality > Initial layer",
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
            "Quality",
            "mm",
            0.04,
            0.6,
            0.005,
            "Resolution versus time. Above ~80% of the nozzle width the extruder cannot lay the line honestly, and the artifact looks under-extruded even at correct flow.",
            None,
        ),
        num(
            "horizontal_expansion",
            "Horizontal expansion",
            Process,
            "Accuracy",
            "mm",
            -0.5,
            0.5,
            0.01,
            "Uniform XY scale-up of the part. The blunt instrument for a consistent dimensional error; use `hole_size_compensation` instead if only holes are wrong.",
            None,
        ),
        num(
            "hole_size_compensation",
            "Hole/Diagonal size compensation",
            Process,
            "Accuracy",
            "mm",
            -0.5,
            0.5,
            0.01,
            "Holes only. If external dimensions are right but pins will not fit, this is the fix — pinch-in shrinks holes, not the outline.",
            None,
        ),
        num(
            "elefant_foot_compensation",
            "Elefant's foot compensation",
            Process,
            "Accuracy",
            "mm",
            0.0,
            0.6,
            0.01,
            "The flare at the bottom of a part from a hot bed. Compensate geometry, or fix the actual cause: too-high bed temperature or too little first-layer cooling.",
            None,
        ),
        num(
            "wall_0_inset",
            "Outer wall inset",
            Process,
            "Accuracy",
            "mm",
            -0.3,
            0.3,
            0.005,
            "Pushes the outer wall in or out without changing any other wall. Small negative values rescue a dimension that is oversize by a hair.",
            None,
        ),
        num(
            "fuzzy_skin_thickness",
            "Fuzzy skin thickness",
            Process,
            "Quality > Fuzzy skin",
            "mm",
            0.0,
            1.0,
            0.02,
            "Deliberate surface noise; hides seam lines and layer streaks on cosmetic parts. Zero unless you want it.",
            None,
        ),
        // ---- Walls: strength, and how many chances to be right --------------
        num(
            "walls_num",
            "Wall loops",
            Process,
            "Strength",
            "",
            1.0,
            12.0,
            1.0,
            "More walls make dimension and strength far less dependent on any one wall being perfect, at the cost of print time.",
            None,
        ),
        num(
            "top_shell_layers",
            "Top shell layers",
            Process,
            "Strength",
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
            "Strength",
            "",
            0.0,
            20.0,
            1.0,
            "Bottom-surface blowouts and first-layer scarring usually want one more of these.",
            None,
        ),
        num(
            "top_surface_flow_ratio",
            "Top surface flow ratio",
            Process,
            "Strength > Flow",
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
            "Strength > Flow",
            "",
            0.60,
            1.30,
            0.01,
            "Infill-only flow, for when infill looks starved but walls measure correct.",
            None,
        ),
        num(
            "internal_solid_infill_flow_ratio",
            "Internal solid infill flow ratio",
            Process,
            "Strength > Flow",
            "",
            0.60,
            1.30,
            0.01,
            "Solid infill buried between walls. Getting this wrong shows up as a hollow knock, never on the surface.",
            None,
        ),
        num(
            "wall_x/y_flow_ratio",
            "Wall X/Y flow ratio",
            Process,
            "Strength > Flow",
            "",
            0.60,
            1.30,
            0.01,
            "Vertical walls only. The right knob when dimensions are off but surfaces look correct.",
            None,
        ),
        num(
            "sparse_infill_density",
            "Infill density",
            Process,
            "Strength",
            "%",
            0.0,
            100.0,
            1.0,
            "Stiffness and how much support the top skin has. Bump it before reaching for flow when tops are sagging.",
            None,
        ),
        choice(
            "seam_position",
            "Seam position",
            Process,
            "Quality > Seam",
            &["nearest", "aligned", "rear", "random"],
            "Where each perimeter loop starts and ends. `aligned` puts the scars on one line; `rear` hides them; `random` scatters them into a texture.",
        ),
        choice(
            "wall_order",
            "Wall order",
            Process,
            "Quality > Precision",
            &[
                "inner Wall/outer wall",
                "inner/outer",
                "outer/inner",
                "outer/inner/inner",
            ],
            "Printing the outer wall last (inner/outer) lets it be ironed against air and keeps dimensions honest; printing it first lets it shrink inward.",
        ),
        // ---- Speed and acceleration: where the machine's limits show up ----
        num(
            "outer_wall_speed",
            "Outer wall",
            Process,
            "Speed > Print speed",
            "mm/s",
            5.0,
            400.0,
            1.0,
            "The surface people judge you on. Ringing, corner chatter and under-extrusion on visible faces all respond here first.",
            Some(Tunable::Velocity),
        ),
        num(
            "inner_wall_speed",
            "Inner wall",
            Process,
            "Speed > Print speed",
            "mm/s",
            5.0,
            500.0,
            1.0,
            "Nobody sees it, so it can be fast — but a fast inner wall beside a slow outer one is where under-extrusion actually starts.",
            None,
        ),
        num(
            "top_surface_speed",
            "Top surface",
            Process,
            "Speed > Print speed",
            "mm/s",
            5.0,
            300.0,
            1.0,
            "Slow it for a smoother, denser top. The cheapest cosmetic upgrade available.",
            None,
        ),
        num(
            "bridge_speed",
            "Bridge",
            Process,
            "Speed > Print speed",
            "mm/s",
            5.0,
            200.0,
            1.0,
            "Sagging bridges want *less* flow and *more* fan, plus a slower speed so the filament has time to cool into shape. Faster stretches them into ropes.",
            None,
        ),
        num(
            "internal_bridge_speed",
            "Internal bridge",
            Process,
            "Speed > Print speed",
            "mm/s",
            5.0,
            200.0,
            1.0,
            "Bridges inside the part, which nobody cools and so nobody believes will work.",
            None,
        ),
        num(
            "travel_speed",
            "Travel speed",
            Process,
            "Speed > Print speed",
            "mm/s",
            10.0,
            600.0,
            10.0,
            "Faster travels mean less time to ooze (fewer strings) and more chance of a layer shift from the acceleration shock.",
            Some(Tunable::Velocity),
        ),
        num(
            "first_layer_speed",
            "First layer speed",
            Process,
            "Speed > Print speed",
            "mm/s",
            5.0,
            120.0,
            1.0,
            "Adhesion is a squish-and-time problem. Half of all 'won't stick' reports are fixed here before any temperature change.",
            None,
        ),
        num(
            "default_acceleration",
            "Default",
            Process,
            "Speed > Acceleration",
            "mm/s²",
            100.0,
            40000.0,
            100.0,
            "Ringing and ghosting scale with it; so does corner overshoot at fixed pressure advance. The single biggest lever on surface echo.",
            Some(Tunable::Accel),
        ),
        num(
            "outer_wall_acceleration",
            "Outer wall",
            Process,
            "Speed > Acceleration",
            "mm/s²",
            100.0,
            40000.0,
            100.0,
            "Cut this and leave the rest alone: ringing disappears from visible faces while the hidden walls keep their speed.",
            Some(Tunable::Accel),
        ),
        num(
            "initial_layer_acceleration",
            "Initial layer",
            Process,
            "Speed > Acceleration",
            "mm/s²",
            50.0,
            10000.0,
            50.0,
            "Low enough that nothing can knock the first layer off the bed.",
            None,
        ),
        num(
            "default_jerk",
            "Jerk",
            Process,
            "Speed > Acceleration",
            "mm/s",
            0.0,
            40.0,
            0.5,
            "OrcaSlicer's name for what Klipper calls `square_corner_velocity` when reconciliation is on. Too high and the toolhead loses steps at corners: a layer shift with a very specific look.",
            Some(Tunable::SquareCornerVelocity),
        ),
        num(
            "machine_max_velocity",
            "Maximum feedrate (X,Y)",
            Machine,
            "Klipper Reconciliation",
            "mm/s",
            10.0,
            600.0,
            10.0,
            "The ceiling OrcaSlicer clips every printed speed against. If a speed setting seems ignored, look here before looking at the slicer's numbers.",
            Some(Tunable::Velocity),
        ),
        num(
            "machine_max_acceleration",
            "Maximum acceleration",
            Machine,
            "Klipper Reconciliation",
            "mm/s²",
            100.0,
            100000.0,
            100.0,
            "Same clipping logic as [`catalog`]'s velocity ceiling, for accelerations.",
            Some(Tunable::Accel),
        ),
        num(
            "machine_min_cruise_ratio",
            "Minimum cruise ratio",
            Machine,
            "Klipper Reconciliation",
            "",
            0.0,
            1.0,
            0.05,
            "Klipper's cornering model, exposed by OrcaSlicer's reconciliation. It rescales printed accelerations, which is how 'I set 3000 and it feels like 1500' happens.",
            None,
        ),
        // ---- Cooling: the most under-used lever ----------------------------
        num(
            "fan_min_speed",
            "Min fan speed",
            Process,
            "Cooling",
            "%",
            0.0,
            100.0,
            5.0,
            "The floor for everything after the first layers. Low on PETG (it wants warmth to bond), high on PLA after layer 3.",
            Some(Tunable::Fan),
        ),
        num(
            "fan_max_speed",
            "Max fan speed",
            Process,
            "Cooling",
            "%",
            0.0,
            100.0,
            5.0,
            "Curing overhangs and bridges, and warping from uneven cooling — 100% on a big PLA wall can pull a corner off the bed.",
            Some(Tunable::Fan),
        ),
        num(
            "close_fan_the_first_x_layers",
            "Turn on the fan after layer N",
            Process,
            "Cooling",
            "",
            0.0,
            20.0,
            1.0,
            "Keeps the first layers hot so they fuse to the bed. First-layer warping and corner lift respond here.",
            None,
        ),
        num(
            "overhang_fan_speed",
            "Overhang fan speed",
            Process,
            "Cooling",
            "%",
            0.0,
            100.0,
            5.0,
            "Cools overhangs so they hold their shape. Paired with `overhang1_speed`..`overhang4_speed`.",
            None,
        ),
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
            Some(Tunable::ExtruderTemp),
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
                "no_brim",
                "outer_only",
                "inner_only",
                "auto_brim",
                "mouse_ears",
            ],
            "`outer_only` fights warping, `inner_only` fights curling on a small footprint, `mouse_ears` anchors corners without the removal work.",
        ),
        num(
            "support_object_xy_distance",
            "Support distance from model",
            Process,
            "Supports > Support Options",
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
            "Supports > Support Options",
            "°",
            10.0,
            89.0,
            1.0,
            "How shallow an overhang must get before it gets support. Raise it to stop drooping on long shallow ramps.",
            None,
        ),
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
            "Not a slicer setting at all, and the answer to most 'fine yesterday, fizzy today' reports. Nylon, PETG and TPU are not optional here.",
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

/// Model-authored names that keep showing up for the same real setting.
fn alias(want: &str) -> String {
    match want {
        "flow" | "flow_ratio" | "filament_flow" => "filament_flow_ratio",
        "pressure_advance_v" | "pa" => "pressure_advance",
        "max_volumetric_speed" | "volumetric_speed" | "melt_flow_ceiling" => {
            "filament_max_volumetric_speed"
        }
        "nozzle_temp" | "hotend_temp" | "nozzle_temperature_print" => "nozzle_temperature",
        "bed_temp" => "bed_temperature",
        "retract_length" | "retraction_distance" => "retraction_length",
        "retract_speed" | "retraction_retract_speed" => "retraction_speed",
        "retraction_speed_after_travel" | "deretract_speed" => "retraction_speed",
        "accel" | "acceleration" | "default_accel" => "default_acceleration",
        "outer_wall_accel" => "outer_wall_acceleration",
        "jerk" | "square_corner_velocity" => "default_jerk",
        "travel_speed_retract" => "travel_speed",
        "part_cooling" | "fan_speed" | "part_fan" => "fan_max_speed",
        "cooling_fan_min" => "fan_min_speed",
        "brim" | "brim_enabled" => "brim_width",
        "wall_count" | "perimeters" | "wall_loops" | "number_of_perimeters" => "walls_num",
        "top_layers" | "top_shell_thickness" => "top_shell_layers",
        "layer_height_first" | "first_layer_height" => "first_layer_height",
        "initial_layer_line_width" => "initial_layer_line_width",
        "hole_compensation" | "hole_size" => "hole_size_compensation",
        "elefant_foot" => "elefant_foot_compensation",
        "z_hop_height" => "z_hop",
        "wipe_tower_enabled" | "wipe_enabled" => "wipe",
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
    fn aliases_land_on_real_settings() {
        for (name, key) in [
            ("flow", "filament_flow_ratio"),
            ("flow_ratio", "filament_flow_ratio"),
            ("pa", "pressure_advance"),
            ("jerk", "default_jerk"),
            ("square_corner_velocity", "default_jerk"),
            ("melt_flow_ceiling", "filament_max_volumetric_speed"),
            ("wall_loops", "walls_num"),
            ("perimeters", "walls_num"),
            ("part_cooling", "fan_max_speed"),
            ("bed_temp", "bed_temperature"),
            ("brim", "brim_width"),
            ("elefant_foot", "elefant_foot_compensation"),
        ] {
            let s = find(name).unwrap_or_else(|| panic!("{name} did not resolve"));
            assert_eq!(s.key, key, "{name}");
        }
        assert_eq!(find("  Flow_Ratio ").unwrap().key, "filament_flow_ratio");
        assert_eq!(find("Flow ratio").unwrap().key, "filament_flow_ratio");
        assert!(find("infinite_speed_knob").is_none());
    }

    #[test]
    fn out_of_envelope_suggestions_are_clamped_and_admitted() {
        let s = find("filament_flow_ratio").unwrap();
        assert_eq!(s.clamp(1.02), (1.02, false));
        assert_eq!(s.clamp(2.5), (1.3, true), "a 250% flow request is refused");
        assert_eq!(s.clamp(f64::NAN), (0.7, true));
        assert!((s.quantize(1.0226) - 1.025).abs() < 1e-9);
        assert!(!s.contains(9.0));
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
    fn every_path_is_clickable_prose() {
        let s = find("outer_wall_speed").unwrap();
        assert_eq!(
            s.path(),
            "Prepare > Process > Speed > Print speed > Outer wall"
        );
        assert!(find("z_offset").unwrap().path().contains("printer.cfg"));
    }

    #[test]
    fn the_prompt_table_is_a_few_kilobytes_not_a_manual() {
        let t = prompt_table();
        assert!(t.lines().count() >= 30);
        assert!(t.len() < 24_000, "prompt budget: {} bytes", t.len());
        assert!(t.contains("filament_max_volumetric_speed"));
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
        assert!(keys_for(Scope::External).contains(&"input_shaper"));
    }
}
