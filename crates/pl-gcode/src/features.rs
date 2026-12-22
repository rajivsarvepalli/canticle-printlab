//! The few kilobytes a model should read instead of the G-code file.
//!
//! Everything here is one fold over [`crate::walk`]. Add a statistic by adding a
//! field and a line in the fold — never by parsing the file again.
//!
//! The numbers fall into two groups. The first needs only motion and exists for
//! any program: flow against the melt ceiling, layers, filament, travel. The
//! second needs the slicer's comments and exists only when the file carries
//! them: per-feature speed and flow, gap fill, solid lines laid over nothing,
//! and how often the nozzle crossed a wall you look at. A file without comments
//! reports the first group and says nothing about the second, rather than
//! guessing at it.

use serde::Serialize;
use std::collections::BTreeMap;

use crate::flow::{self, Extruder, FlowCeiling, FlowReport, Tally};
use crate::raster::{Grid, PLASTIC, VISIBLE_WALL};
use crate::{Command, Event, Feature, Kind, Step, Walk};

/// Per-layer aggregates, the resolution at which defects are localized.
#[derive(Debug, Clone, Serialize)]
pub struct LayerStats {
    /// Zero-based layer index.
    pub layer: usize,
    /// Z the layer is printed at, mm.
    pub z_mm: f64,
    /// Byte offset of this layer's first move, for quoting the source.
    pub gcode_byte_start: usize,
    /// Total path length, mm.
    pub path_mm: f64,
    /// Length of the moves that lay plastic, mm.
    pub extruding_mm: f64,
    /// Peak volumetric flow requested in this layer, mm³/s.
    pub max_flow_mm3_s: f64,
    /// Retractions issued during this layer.
    pub retractions: usize,
    /// Trips longer than [`LayerStats::LONG_TRAVEL_MM`] — the ones that leave a
    /// string if retraction and wiping are wrong.
    pub long_travels: usize,
    /// Time in the layer from distance and feedrate alone, seconds. Real time
    /// is longer: acceleration is not modelled.
    pub seconds: f64,
}

impl LayerStats {
    /// Trips above this length are the ones that visibly string.
    pub const LONG_TRAVEL_MM: f64 = 15.0;
}

/// What one kind of line was asked to do, over the whole print.
#[derive(Debug, Clone, Serialize)]
pub struct FeatureStats {
    /// Which feature.
    pub feature: Feature,
    /// The name OrcaSlicer shows for it.
    pub label: &'static str,
    /// Extruded path, mm.
    pub length_mm: f64,
    /// Its share of the plastic in the print, 0..1.
    pub share_of_plastic: f64,
    /// Separate pieces: each is a place the nozzle starts and stops.
    pub pieces: usize,
    /// The speed most of its length is printed at, mm/s.
    pub speed_mm_s: f64,
    /// The fastest it is printed, mm/s.
    pub speed_max_mm_s: f64,
    /// Requested flow at the middle of its length, mm³/s.
    pub flow_mm3_s: f64,
    /// Requested flow that 90% of its length stays under, mm³/s.
    pub flow_p90_mm3_s: f64,
    /// The most it ever asks for, mm³/s.
    pub flow_max_mm3_s: f64,
}

/// Trips between two different objects on the plate.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct BetweenObjects {
    /// How many trips.
    pub count: usize,
    /// Their total length, mm.
    pub total_mm: f64,
    /// The shortest, mm.
    pub shortest_mm: f64,
    /// The longest, mm.
    pub longest_mm: f64,
    /// How many were made without pulling the filament back.
    pub unretracted: usize,
    /// The least the filament was pulled back on any of them that were, mm.
    /// What "retracted" means for these trips, at its weakest.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub least_pull_mm: Option<f64>,
}

/// Moves that lay nothing. One trip is every travel move between two lines.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct TravelStats {
    /// Trips.
    pub count: usize,
    /// Their total length, mm.
    pub total_mm: f64,
    /// The longest, mm.
    pub longest_mm: f64,
    /// Trips longer than [`LayerStats::LONG_TRAVEL_MM`].
    pub long_count: usize,
    /// Total length of those, mm.
    pub long_mm: f64,
    /// Trips between two lines made with the nozzle lifted above both.
    pub hopped: usize,
    /// Trips of [`UNRETRACTED_MIN_MM`] or more made with the filament still at
    /// the nozzle.
    pub unretracted_count: usize,
    /// Total length of those, mm.
    pub unretracted_mm: f64,
    /// Trips from one object to another, when the file names its objects.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub between_objects: Option<BetweenObjects>,
}

/// A trip this long with the filament not pulled back has time to ooze.
pub const UNRETRACTED_MIN_MM: f64 = 2.0;

/// How the filament was pulled back.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct RetractionStats {
    /// Retractions.
    pub count: usize,
    /// The length most trips were retracted by, mm. Absent with firmware
    /// retraction, where the length is the firmware's and not in the file.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub typical_mm: Option<f64>,
    /// Share of trips of [`UNRETRACTED_MIN_MM`] or more that were retracted, 0..1.
    pub share_of_trips: f64,
    /// Retractions finished with a wipe.
    pub wipes: usize,
    /// `G10`/`G11` were used.
    pub firmware: bool,
}

/// Filler between walls that do not quite meet.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct GapFill {
    /// Separate pieces.
    pub pieces: usize,
    /// The middle piece length, mm.
    pub median_piece_mm: f64,
    /// Pieces shorter than 2 mm: a start and a stop with nothing in between.
    pub short_pieces: usize,
    /// Total length, mm.
    pub length_mm: f64,
    /// Share of the plastic in the print, 0..1.
    pub share_of_plastic: f64,
    /// The most flow one piece asks for, mm³/s.
    pub peak_flow_mm3_s: f64,
}

/// One layer's lines of one kind, checked against the layer below.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct UnsupportedLayer {
    /// Zero-based layer index.
    pub layer: usize,
    /// Z it is printed at, mm.
    pub z_mm: f64,
    /// Which feature.
    pub feature: Feature,
    /// The name OrcaSlicer shows for it.
    pub label: &'static str,
    /// Length of those lines in the layer, mm.
    pub length_mm: f64,
    /// Of that, the length with no plastic in the layer directly below, mm.
    pub over_air_mm: f64,
    /// The longest unbroken stretch over nothing, mm.
    pub longest_span_mm: f64,
    /// The speed most of it is printed at, mm/s.
    pub speed_mm_s: f64,
}

/// A solid line with this much of it unbroken over nothing is not resting on
/// the layer below. Sparse infill at ordinary densities leaves gaps well under it.
pub const HANGING_SPAN_MM: f64 = 5.0;

impl UnsupportedLayer {
    /// The layer's lines are hanging, not resting: a long stretch over nothing,
    /// and a good part of their length in the air.
    #[must_use]
    pub fn hangs(&self) -> bool {
        self.longest_span_mm >= HANGING_SPAN_MM && self.over_air_mm >= 0.3 * self.length_mm
    }
}

/// Lines laid over nothing: each line's centre checked against the plastic of
/// the layer directly below it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Unsupported {
    /// Layers that had a layer below to be checked against.
    pub layers_checked: usize,
    /// Solid infill and top surface, total, mm.
    pub solid_mm: f64,
    /// Of that, over nothing, mm.
    pub solid_over_air_mm: f64,
    /// The longest unbroken stretch of a solid line over nothing, mm.
    pub longest_solid_span_mm: f64,
    /// The layers where solid lines are most in the air, the worst five.
    pub solid: Vec<UnsupportedLayer>,
    /// How many layers have solid lines that hang, counted before the list
    /// above was cut to five.
    pub hanging_layers: usize,
    /// The longest unbroken stretch any bridge line spans, mm.
    pub longest_bridge_span_mm: f64,
    /// The layers with the longest bridges. A bridge is meant to span; its
    /// length and speed are what decide whether it sags.
    pub bridges: Vec<UnsupportedLayer>,
    /// False when the print was too large to check in full.
    pub complete: bool,
}

/// What happens on the walls a person looks at.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct VisibleWall {
    /// Separate pieces of outer wall: each start and each end can leave a mark.
    pub pieces: usize,
    /// Times the wall drops to half speed or less from 100 mm/s or more: where
    /// pressure in the nozzle has to go somewhere.
    pub hard_brakes: usize,
    /// Times a trip passes over an outer wall.
    pub crossings: usize,
    /// Of those, with the filament not pulled back.
    pub crossings_unretracted: usize,
    /// Layers in which at least one trip crosses an outer wall.
    pub layers_crossed: usize,
}

/// One argument of a runtime command, across every use in the file.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct RuntimeParam {
    /// `S`, `ADVANCE`, `ACCEL`, …
    pub name: String,
    /// How many times the command was given with this argument.
    pub count: usize,
    /// The smallest value given.
    pub min: f64,
    /// The largest value given.
    pub max: f64,
    /// How many times it was given as zero: a heater or a fan switched off.
    pub zeros: usize,
    /// The first value given.
    pub first: f64,
    /// The last value given.
    pub last: f64,
}

/// A command that changes the machine without moving it, summarised.
///
/// A sliced file can carry thousands of these — one acceleration change per
/// feature — and the first sixty-four lines of them say nothing about the
/// print. The count and the range do, and they also say whether a value typed
/// at the console would survive: a setting the file re-issues every feature is
/// overwritten within a second.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct RuntimeCommand {
    /// The command, uppercase.
    pub op: String,
    /// How many times it appears.
    pub count: usize,
    /// Its arguments.
    pub params: Vec<RuntimeParam>,
}

/// The full feature record. Serialized as `features.json` next to the images.
#[derive(Debug, Clone, Serialize)]
pub struct Features {
    /// Number of lines in the source, as a sanity check on the parse.
    pub lines: usize,
    /// Layers printed.
    pub layers: usize,
    /// Height of the highest plastic, mm.
    pub height_mm: f64,
    /// Filament that left the nozzle, mm.
    pub filament_mm: f64,
    /// Of that, what left it before the slicer's first layer began: a purge
    /// line in the start G-code. Some slicers count it in their total and
    /// some do not.
    pub filament_before_first_layer_mm: f64,
    /// Estimated print duration from the motion alone, minutes. Klipper's own
    /// estimate is better (it knows accelerations); this is the floor.
    pub min_minutes: f64,
    /// Per-layer statistics.
    pub layer_stats: Vec<LayerStats>,
    /// Retraction events.
    pub retractions: usize,
    /// Middle trip length, mm.
    pub median_travel_mm: f64,
    /// The melt-limit check. Present whenever a ceiling was supplied.
    pub flow: Option<FlowReport>,
    /// Runtime commands that override the slicer, in source order, first 64.
    pub firmware_overrides: Vec<String>,
    /// The slicer marked its layers, so the layer numbers are its own.
    pub layer_markers: bool,
    /// The slicer named its features, so the per-feature numbers exist.
    pub annotated: bool,
    /// Objects on the plate, as the file names them.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub objects: Vec<String>,
    /// Per-feature speed and flow. Empty unless `annotated`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub by_feature: Vec<FeatureStats>,
    /// Moves that lay nothing.
    pub travel: TravelStats,
    /// How the filament was pulled back.
    pub retraction: RetractionStats,
    /// Filler between walls, when the print has any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gap_fill: Option<GapFill>,
    /// Lines laid over nothing. Present only when `annotated`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unsupported: Option<Unsupported>,
    /// What happens on the visible walls. Present only when `annotated`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visible_wall: Option<VisibleWall>,
    /// Runtime commands, summarised.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub runtime: Vec<RuntimeCommand>,
}

impl Features {
    /// Serialize to pretty JSON — this is the artifact the LLM is given.
    ///
    /// If this ever exceeds ~30 KB, drop `layer_stats` to a summary plus the
    /// layers near a defect rather than truncating the whole thing.
    pub fn to_json(&self) -> String {
        serde_json::to_string_pretty(self).unwrap_or_else(|e| format!("{{\"error\":{e:?}}}"))
    }

    /// One feature's numbers, when the file labelled it.
    #[must_use]
    pub fn feature(&self, feature: Feature) -> Option<&FeatureStats> {
        self.by_feature.iter().find(|f| f.feature == feature)
    }

    /// One runtime command's summary.
    #[must_use]
    pub fn runtime_command(&self, op: &str) -> Option<&RuntimeCommand> {
        self.runtime.iter().find(|c| c.op == op)
    }
}

/// What the analysis needs to know that the program does not say.
#[derive(Debug, Clone)]
pub struct Options<'a> {
    /// Filament geometry.
    pub extruder: Extruder,
    /// The hotend's melt ceiling, when one is known.
    pub ceiling: Option<&'a FlowCeiling>,
    /// Nozzle temperature to assume until the program sets one. Printers that
    /// heat in a start macro never set it in the file.
    pub start_temp_c: Option<f64>,
    /// Line width to assume where the slicer did not announce one, mm.
    pub default_width_mm: f64,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Self {
            extruder: Extruder::default(),
            ceiling: None,
            start_temp_c: None,
            default_width_mm: 0.45,
        }
    }
}

/// Cells the layer grids may stamp before the geometric checks stop. A
/// kilogram of plastic is about three hundred million.
const RASTER_BUDGET: usize = 400_000_000;
/// A layer's lines of one kind shorter than this are not worth a row.
const MIN_ROW_MM: f64 = 5.0;
/// A layer more than this far above the last one is not resting on it.
const MAX_LAYER_GAP_MM: f64 = 1.5;

/// A length-weighted histogram over rounded keys.
#[derive(Debug, Default)]
struct Weighted(BTreeMap<u32, f64>);

impl Weighted {
    fn add(&mut self, key: f64, weight: f64) {
        *self.0.entry(key.max(0.0).round() as u32).or_insert(0.0) += weight;
    }

    /// The key carrying the most weight.
    fn mode(&self) -> f64 {
        self.0
            .iter()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map_or(0.0, |(k, _)| f64::from(*k))
    }

    /// The key at which `p` of the weight has been passed.
    fn quantile(&self, p: f64) -> f64 {
        let total: f64 = self.0.values().sum();
        let mut seen = 0.0;
        for (k, w) in &self.0 {
            seen += w;
            if seen >= p * total {
                return f64::from(*k);
            }
        }
        self.0.keys().next_back().map_or(0.0, |k| f64::from(*k))
    }
}

/// Flow is binned to this many steps per mm³/s.
const FLOW_BINS: f64 = 4.0;

#[derive(Debug, Default)]
struct FeatureTally {
    length: f64,
    volume: f64,
    pieces: usize,
    speeds: Weighted,
    flows: Weighted,
    speed_max: f64,
    flow_max: f64,
}

#[derive(Debug)]
struct Trip {
    slot: usize,
    path: Vec<(f64, f64)>,
    length: f64,
    retracted: bool,
    /// Filament pulled back when the trip began, mm.
    pulled_mm: f64,
    /// The height of the line it left, mm.
    depart_z: f64,
    /// The highest the nozzle was while it travelled, mm.
    top_z: f64,
    from_object: Option<u16>,
}

#[derive(Debug)]
struct Piece {
    feature: Feature,
    object: Option<u16>,
    layer: usize,
    length: f64,
    peak_flow: f64,
}

#[derive(Debug, Default)]
struct Hanging {
    z: f64,
    length: f64,
    over_air: f64,
    longest: f64,
    speeds: Weighted,
}

/// One object's plastic: the layer being printed and the last one printed.
///
/// Kept per object because objects on one plate need not share their layers. A
/// short part beside a tall one ends early, and a part with its own layer
/// heights prints on Z values the others skip; "the layer below" is the last
/// layer *this object* printed, not the last layer anything printed.
#[derive(Debug, Default)]
struct ObjectLayers {
    current: Grid,
    below: Grid,
    current_z: Option<f64>,
    below_z: Option<f64>,
}

#[derive(Debug)]
struct RuntimeTally {
    op: String,
    count: usize,
    params: Vec<RuntimeParam>,
}

struct Fold<'a> {
    opts: Options<'a>,
    area: f64,
    layers: Vec<LayerStats>,
    layer_z_known: bool,
    filament: f64,
    filament_before_print: f64,
    volume: f64,
    seconds: f64,
    height: f64,
    last_z: f64,
    /// The height of the last line printed, mm.
    print_z: f64,
    retractions: usize,
    wipes: usize,
    last_kind: Option<Kind>,
    pulled: BTreeMap<u32, usize>,
    trips: Vec<f64>,
    travel: TravelStats,
    retracted_trips: usize,
    eligible_trips: usize,
    between: Option<BetweenObjects>,
    trip: Option<Trip>,
    done_trips: Vec<Trip>,
    last_object: Option<u16>,
    features: BTreeMap<Feature, FeatureTally>,
    piece: Option<Piece>,
    gap_pieces: Vec<f64>,
    gap_peak: f64,
    wall: VisibleWall,
    wall_speed: Option<f64>,
    wall_width: f64,
    annotated: bool,
    raster_on: bool,
    raster_complete: bool,
    stamped: usize,
    plastic: Vec<ObjectLayers>,
    walls: Grid,
    layers_checked: usize,
    hanging: BTreeMap<Feature, Hanging>,
    rows: Vec<UnsupportedLayer>,
    runtime: Vec<RuntimeTally>,
    overrides: Vec<String>,
    tally: Option<Tally<'a>>,
}

impl<'a> Fold<'a> {
    fn new(opts: Options<'a>) -> Self {
        let tally = opts.ceiling.map(|c| Tally::new(c, opts.start_temp_c));
        Self {
            area: opts.extruder.cross_section_mm2(),
            opts,
            layers: Vec::new(),
            layer_z_known: false,
            filament: 0.0,
            filament_before_print: 0.0,
            volume: 0.0,
            seconds: 0.0,
            height: 0.0,
            last_z: 0.0,
            print_z: 0.0,
            retractions: 0,
            wipes: 0,
            last_kind: None,
            pulled: BTreeMap::new(),
            trips: Vec::new(),
            travel: TravelStats::default(),
            retracted_trips: 0,
            eligible_trips: 0,
            between: None,
            trip: None,
            done_trips: Vec::new(),
            last_object: None,
            features: BTreeMap::new(),
            piece: None,
            gap_pieces: Vec::new(),
            gap_peak: 0.0,
            wall: VisibleWall::default(),
            wall_speed: None,
            wall_width: 0.0,
            annotated: false,
            raster_on: false,
            raster_complete: true,
            stamped: 0,
            plastic: Vec::new(),
            walls: Grid::new(),
            layers_checked: 0,
            hanging: BTreeMap::new(),
            rows: Vec::new(),
            runtime: Vec::new(),
            overrides: Vec::new(),
            tally,
        }
    }

    fn command(&mut self, cmd: &Command) {
        if let Some(t) = self.tally.as_mut() {
            t.command(cmd);
        }
        if !crate::is_runtime_command(&cmd.op) {
            return;
        }
        if self.overrides.len() < 64 {
            self.overrides.push(cmd.raw.clone());
        }
        let at = match self.runtime.iter().position(|r| r.op == cmd.op) {
            Some(i) => i,
            None => {
                self.runtime.push(RuntimeTally {
                    op: cmd.op.clone(),
                    count: 0,
                    params: Vec::new(),
                });
                self.runtime.len() - 1
            }
        };
        let entry = &mut self.runtime[at];
        entry.count += 1;
        let letters = cmd.args.iter().map(|(l, v)| (l.to_string(), *v));
        let named = cmd.named.iter().map(|(k, v)| (k.clone(), *v));
        for (name, value) in letters.chain(named) {
            match entry.params.iter_mut().find(|p| p.name == name) {
                Some(p) => {
                    p.count += 1;
                    p.min = p.min.min(value);
                    p.max = p.max.max(value);
                    p.last = value;
                    p.zeros += usize::from(value == 0.0);
                }
                None => entry.params.push(RuntimeParam {
                    name,
                    count: 1,
                    min: value,
                    max: value,
                    zeros: usize::from(value == 0.0),
                    first: value,
                    last: value,
                }),
            }
        }
    }

    /// A line of one feature ended: the nozzle stopped, moved or changed job.
    fn end_piece(&mut self) {
        self.wall_speed = None;
        let Some(p) = self.piece.take() else {
            return;
        };
        self.features.entry(p.feature).or_default().pieces += 1;
        if p.feature.is_visible_wall() {
            self.wall.pieces += 1;
        }
        if p.feature == Feature::GapFill {
            self.gap_pieces.push(p.length);
            self.gap_peak = self.gap_peak.max(p.peak_flow);
        }
    }

    /// A trip ended at `to_object`, on a line printed at `landing_z` (or at
    /// the end of the program, with neither).
    fn end_trip(&mut self, to_object: Option<u16>, landing_z: Option<f64>) {
        let Some(t) = self.trip.take() else {
            return;
        };
        self.trips.push(t.length);
        self.travel.count += 1;
        self.travel.total_mm += t.length;
        self.travel.longest_mm = self.travel.longest_mm.max(t.length);
        if t.length > LayerStats::LONG_TRAVEL_MM {
            self.travel.long_count += 1;
            self.travel.long_mm += t.length;
            if let Some(l) = self.layers.get_mut(t.slot) {
                l.long_travels += 1;
            }
        }
        // Lifted, if the nozzle travelled above both the line it left and the
        // line it came down to print. Against the layer in progress alone, the
        // move up into every new layer is a hop in a file that has none;
        // against the landing alone, so is every trip to a wall that starts
        // low, on a scarf seam. The trip that lands on no line, the park at
        // the end of the program, is not a lift between lines.
        let lifted = landing_z.is_some_and(|z| t.top_z - z.max(t.depart_z) > crate::HOP_MM);
        if lifted {
            self.travel.hopped += 1;
        }
        if t.length >= UNRETRACTED_MIN_MM {
            self.eligible_trips += 1;
            if t.retracted {
                self.retracted_trips += 1;
            } else {
                self.travel.unretracted_count += 1;
                self.travel.unretracted_mm += t.length;
            }
        }
        if let (Some(a), Some(b)) = (t.from_object, to_object) {
            if a != b {
                let b = self.between.get_or_insert(BetweenObjects {
                    count: 0,
                    total_mm: 0.0,
                    shortest_mm: f64::MAX,
                    longest_mm: 0.0,
                    unretracted: 0,
                    least_pull_mm: None,
                });
                b.count += 1;
                b.total_mm += t.length;
                b.shortest_mm = b.shortest_mm.min(t.length);
                b.longest_mm = b.longest_mm.max(t.length);
                if t.retracted {
                    b.least_pull_mm =
                        Some(b.least_pull_mm.map_or(t.pulled_mm, |v| v.min(t.pulled_mm)));
                } else {
                    b.unretracted += 1;
                }
            }
        }
        if self.raster_on {
            self.done_trips.push(t);
        }
    }

    /// The layer in progress is complete: check its trips against its walls,
    /// file its hanging lines, and make it the layer below.
    fn end_layer(&mut self) {
        if !self.raster_on {
            self.done_trips.clear();
            self.hanging.clear();
            return;
        }
        let margin = self.wall_width.max(0.4);
        let mut crossed = 0usize;
        for t in self.done_trips.drain(..) {
            let n = self.walls.crossings(&t.path, VISIBLE_WALL, margin);
            crossed += n;
            self.wall.crossings += n;
            if !t.retracted {
                self.wall.crossings_unretracted += n;
            }
        }
        if crossed > 0 {
            self.wall.layers_crossed += 1;
        }
        let layer = self.layers.last().map_or(0, |l| l.layer);
        if !self.hanging.is_empty() {
            self.layers_checked += 1;
        }
        for (feature, h) in std::mem::take(&mut self.hanging) {
            if h.length < MIN_ROW_MM {
                continue;
            }
            self.rows.push(UnsupportedLayer {
                layer,
                z_mm: round(h.z),
                feature,
                label: feature.label(),
                length_mm: round(h.length),
                over_air_mm: round(h.over_air),
                longest_span_mm: round(h.longest),
                speed_mm_s: h.speeds.mode(),
            });
        }
        self.walls.clear();
        for o in &mut self.plastic {
            // An object that printed nothing in this layer keeps the layer it
            // last printed as the one below its next.
            if let Some(z) = o.current_z.take() {
                std::mem::swap(&mut o.below, &mut o.current);
                o.current.clear();
                o.below_z = Some(z);
            }
        }
    }

    fn step(&mut self, s: &Step) {
        let m = &s.mv;
        if self.layers.last().is_none_or(|l| l.layer != m.layer) {
            if !self.layers.is_empty() {
                self.end_piece();
                self.end_layer();
            }
            self.layers.push(LayerStats {
                layer: m.layer,
                z_mm: if s.layer_z_mm > 0.0 {
                    s.layer_z_mm
                } else {
                    m.z_mm
                },
                gcode_byte_start: m.byte,
                path_mm: 0.0,
                extruding_mm: 0.0,
                max_flow_mm3_s: 0.0,
                retractions: 0,
                long_travels: 0,
                seconds: 0.0,
            });
            self.layer_z_known = false;
        }
        let slot = self.layers.len() - 1;

        let distance = if m.xy_mm > 1e-9 {
            m.xy_mm
        } else if m.e_mm.abs() > 1e-9 {
            m.e_mm.abs()
        } else {
            (m.z_mm - self.last_z).abs()
        };
        // The higher end of this move: a travel may climb or come down as it goes.
        let top_z = self.last_z.max(m.z_mm);
        self.last_z = m.z_mm;
        let secs = if m.feedrate_mm_s > 1e-9 {
            distance / m.feedrate_mm_s
        } else {
            0.0
        };
        self.seconds += secs;
        self.layers[slot].seconds += secs;
        self.layers[slot].path_mm += m.xy_mm;

        let requested = flow::requested(s, self.area);
        if let (Some(f), Some(t)) = (requested, self.tally.as_mut()) {
            t.observe(s, f);
        }

        match s.kind {
            Kind::Extrude => self.extrude(s, slot, requested.unwrap_or(0.0)),
            // Moving to where the first line starts is not a trip between lines:
            // nothing has been printed yet for it to string from.
            Kind::Travel if self.volume <= 0.0 => self.end_piece(),
            Kind::Travel => {
                self.end_piece();
                let trip = self.trip.get_or_insert_with(|| Trip {
                    slot,
                    path: vec![s.from],
                    length: 0.0,
                    retracted: s.retracted_mm > 0.01,
                    pulled_mm: s.retracted_mm,
                    depart_z: self.print_z,
                    top_z,
                    from_object: self.last_object,
                });
                if trip.path.len() == 1 && trip.retracted {
                    *self
                        .pulled
                        .entry((s.retracted_mm * 100.0).round() as u32)
                        .or_insert(0) += 1;
                }
                trip.path.push(s.to);
                trip.length += m.xy_mm;
                trip.top_z = trip.top_z.max(top_z);
            }
            Kind::Wipe => {
                self.end_piece();
                if self.last_kind != Some(Kind::Wipe) {
                    self.wipes += 1;
                }
            }
            Kind::Retract => {
                self.end_piece();
                self.retractions += 1;
                self.layers[slot].retractions += 1;
            }
            Kind::Unretract => {
                self.end_piece();
                // Anything pushed beyond what was pulled back is plastic.
                let extra = m.e_mm - s.retracted_mm;
                if extra > 1e-9 {
                    self.laid(extra, s.in_print);
                }
            }
            Kind::Prime => {
                self.end_piece();
                self.laid(m.e_mm, s.in_print);
            }
            Kind::Lift => {}
        }
        if s.kind != Kind::Lift {
            self.last_kind = Some(s.kind);
        }
    }

    /// Filament that left the nozzle.
    fn laid(&mut self, mm: f64, in_print: bool) {
        self.filament += mm;
        if !in_print {
            self.filament_before_print += mm;
        }
    }

    fn extrude(&mut self, s: &Step, slot: usize, flow: f64) {
        let m = &s.mv;
        self.end_trip(s.object, Some(m.z_mm));
        self.last_object = s.object;
        self.laid(m.e_mm, s.in_print);
        self.volume += m.e_mm * self.area;
        self.height = self.height.max(m.z_mm);
        self.print_z = m.z_mm;

        let layer = &mut self.layers[slot];
        layer.extruding_mm += m.xy_mm;
        layer.max_flow_mm3_s = layer.max_flow_mm3_s.max(flow);
        if !self.layer_z_known {
            layer.z_mm = if s.layer_z_mm > 0.0 {
                s.layer_z_mm
            } else {
                m.z_mm
            };
            self.layer_z_known = true;
        }

        let f = self.features.entry(s.feature).or_default();
        f.length += m.xy_mm;
        f.volume += m.e_mm * self.area;
        f.speeds.add(m.feedrate_mm_s, m.xy_mm);
        f.flows.add(flow * FLOW_BINS, m.xy_mm);
        f.speed_max = f.speed_max.max(m.feedrate_mm_s);
        f.flow_max = f.flow_max.max(flow);

        // One piece is an unbroken run of one feature on one object.
        let same = self
            .piece
            .as_ref()
            .is_some_and(|p| p.feature == s.feature && p.object == s.object && p.layer == m.layer);
        if !same {
            self.end_piece();
            self.piece = Some(Piece {
                feature: s.feature,
                object: s.object,
                layer: m.layer,
                length: 0.0,
                peak_flow: 0.0,
            });
        }
        if let Some(p) = self.piece.as_mut() {
            p.length += m.xy_mm;
            p.peak_flow = p.peak_flow.max(flow);
        }

        if s.feature.is_visible_wall() {
            if let Some(before) = self.wall_speed {
                if before >= 100.0 && m.feedrate_mm_s <= 0.5 * before {
                    self.wall.hard_brakes += 1;
                }
            }
            self.wall_speed = Some(m.feedrate_mm_s);
        } else {
            self.wall_speed = None;
        }

        if s.feature != Feature::Unknown && !self.annotated {
            self.annotated = true;
            self.raster_on = true;
        }
        if !self.raster_on {
            return;
        }
        let z = if s.layer_z_mm > 0.0 {
            s.layer_z_mm
        } else {
            m.z_mm
        };
        let at = s.object.map_or(0, |o| usize::from(o) + 1);
        if self.plastic.len() <= at {
            self.plastic.resize_with(at + 1, ObjectLayers::default);
        }
        let object = &mut self.plastic[at];
        if s.feature.rests_on_the_layer_below() || s.feature.is_bridge() {
            if let Some(below_z) = object.below_z {
                // Only a layer that sits directly on the last one can be held
                // against it: a second object printed after the first starts
                // again from the bed.
                if z > below_z + 1e-6 && z - below_z < MAX_LAYER_GAP_MM {
                    let (air, longest) = object.below.uncovered(s.from, s.to, PLASTIC);
                    let h = self.hanging.entry(s.feature).or_default();
                    h.z = z;
                    h.length += m.xy_mm;
                    h.over_air += air;
                    h.longest = h.longest.max(longest);
                    h.speeds.add(m.feedrate_mm_s, m.xy_mm);
                }
            }
        }
        let width = if s.width_mm > 0.0 {
            s.width_mm
        } else {
            self.opts.default_width_mm
        };
        self.stamped += object.current.stamp(s.from, s.to, width, PLASTIC);
        if object.current_z.is_none() {
            object.current_z = Some(z);
        }
        if s.feature.is_visible_wall() {
            self.wall_width = width;
            self.stamped += self.walls.stamp(s.from, s.to, width, VISIBLE_WALL);
        }
        if self.stamped > RASTER_BUDGET {
            self.raster_on = false;
            self.raster_complete = false;
        }
    }

    fn finish(mut self, walk: Walk) -> Features {
        self.end_piece();
        self.end_trip(None, None);
        if !self.layers.is_empty() {
            self.end_layer();
        }

        self.trips.sort_by(f64::total_cmp);
        let median_travel_mm = median(&self.trips);

        let total_volume = self.volume.max(1e-12);
        let mut by_feature: Vec<FeatureStats> = if self.annotated {
            self.features
                .iter()
                .filter(|(_, t)| t.length > 0.0)
                .map(|(feature, t)| FeatureStats {
                    feature: *feature,
                    label: feature.label(),
                    length_mm: round(t.length),
                    share_of_plastic: round(t.volume / total_volume),
                    pieces: t.pieces,
                    speed_mm_s: t.speeds.mode(),
                    speed_max_mm_s: round(t.speed_max),
                    flow_mm3_s: t.flows.quantile(0.5) / FLOW_BINS,
                    flow_p90_mm3_s: t.flows.quantile(0.9) / FLOW_BINS,
                    flow_max_mm3_s: round(t.flow_max),
                })
                .collect()
        } else {
            Vec::new()
        };
        by_feature.sort_by(|a, b| b.share_of_plastic.total_cmp(&a.share_of_plastic));

        let gap_fill = self
            .features
            .get(&Feature::GapFill)
            .filter(|t| t.length > 0.0)
            .map(|t| {
                self.gap_pieces.sort_by(f64::total_cmp);
                GapFill {
                    pieces: self.gap_pieces.len(),
                    median_piece_mm: round(median(&self.gap_pieces)),
                    short_pieces: self.gap_pieces.iter().filter(|l| **l < 2.0).count(),
                    length_mm: round(t.length),
                    share_of_plastic: round(t.volume / total_volume),
                    peak_flow_mm3_s: round(self.gap_peak),
                }
            });

        let unsupported = self.annotated.then(|| {
            let (mut solid, mut bridges): (Vec<_>, Vec<_>) = self
                .rows
                .iter()
                .cloned()
                .partition(|r| r.feature.rests_on_the_layer_below());
            let solid_mm: f64 = solid.iter().map(|r| r.length_mm).sum();
            let solid_over_air_mm: f64 = solid.iter().map(|r| r.over_air_mm).sum();
            let longest_solid = solid.iter().map(|r| r.longest_span_mm).fold(0.0, f64::max);
            let longest_bridge = bridges
                .iter()
                .map(|r| r.longest_span_mm)
                .fold(0.0, f64::max);
            let hanging_layers = solid.iter().filter(|r| r.hangs()).count();
            solid.sort_by(|a, b| b.over_air_mm.total_cmp(&a.over_air_mm));
            solid.truncate(5);
            bridges.sort_by(|a, b| b.longest_span_mm.total_cmp(&a.longest_span_mm));
            bridges.truncate(3);
            Unsupported {
                layers_checked: self.layers_checked,
                solid_mm: round(solid_mm),
                solid_over_air_mm: round(solid_over_air_mm),
                longest_solid_span_mm: longest_solid,
                solid,
                hanging_layers,
                longest_bridge_span_mm: longest_bridge,
                bridges,
                complete: self.raster_complete,
            }
        });

        let mut travel = self.travel.clone();
        travel.total_mm = round(travel.total_mm);
        travel.longest_mm = round(travel.longest_mm);
        travel.long_mm = round(travel.long_mm);
        travel.unretracted_mm = round(travel.unretracted_mm);
        travel.between_objects = self.between.take().map(|mut b| {
            b.total_mm = round(b.total_mm);
            b.shortest_mm = round(b.shortest_mm);
            b.longest_mm = round(b.longest_mm);
            b.least_pull_mm = b.least_pull_mm.map(round);
            b
        });

        let typical_mm = (!walk.firmware_retraction)
            .then(|| {
                self.pulled
                    .iter()
                    .max_by_key(|(_, n)| **n)
                    .map(|(mm, _)| f64::from(*mm) / 100.0)
            })
            .flatten();

        let runtime = self
            .runtime
            .into_iter()
            .map(|r| RuntimeCommand {
                op: r.op,
                count: r.count,
                params: r.params,
            })
            .collect();

        Features {
            lines: walk.lines,
            layers: self.layers.len(),
            height_mm: self.height,
            filament_mm: self.filament,
            filament_before_first_layer_mm: self.filament_before_print,
            min_minutes: self.seconds / 60.0,
            layer_stats: self.layers,
            retractions: self.retractions,
            median_travel_mm,
            flow: self.tally.map(Tally::finish),
            firmware_overrides: self.overrides,
            layer_markers: walk.layer_markers,
            annotated: self.annotated,
            objects: walk.objects.into_iter().take(24).collect(),
            by_feature,
            travel,
            retraction: RetractionStats {
                count: self.retractions,
                typical_mm,
                share_of_trips: if self.eligible_trips == 0 {
                    0.0
                } else {
                    round(self.retracted_trips as f64 / self.eligible_trips as f64)
                },
                wipes: self.wipes,
                firmware: walk.firmware_retraction,
            },
            gap_fill,
            unsupported,
            visible_wall: self.annotated.then_some(self.wall),
            runtime,
        }
    }
}

fn median(sorted: &[f64]) -> f64 {
    match sorted.len() {
        0 => 0.0,
        n if n % 2 == 1 => sorted[n / 2],
        n => (sorted[n / 2 - 1] + sorted[n / 2]) / 2.0,
    }
}

fn round(v: f64) -> f64 {
    if v.is_finite() {
        (v * 1e3).round() / 1e3
    } else {
        v
    }
}

/// Analyze a program. `ceiling` is optional so the same call works before the
/// printer's melt curve has been measured.
#[must_use]
pub fn analyze(program: &str, extruder: &Extruder, ceiling: Option<&FlowCeiling>) -> Features {
    analyze_with(
        program,
        Options {
            extruder: *extruder,
            ceiling,
            ..Options::default()
        },
    )
}

/// [`analyze`], with what the settings block says about temperature and width.
#[must_use]
pub fn analyze_with(program: &str, opts: Options<'_>) -> Features {
    let mut fold = Fold::new(opts);
    let walk = crate::walk(program, |ev| match ev {
        Event::Step(step) => fold.step(&step),
        Event::Command { cmd, .. } => fold.command(cmd),
    });
    fold.finish(walk)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "G90\nG92 E0\nM104 S210\nG1 Z0.2 F1200\nG1 X10 E1 F1200\nG1 X40\nG1 Z0.4 F1200\nG1 X10 E3 F1200\nG1 E-0.5\n";

    #[test]
    fn counts_layers_and_filament() {
        let f = analyze(SAMPLE, &Extruder::default(), None);
        assert_eq!(f.layers, 2);
        // Absolute E: the moves ask for E=1.0 then E=3.0, so 3 mm of filament total.
        assert!((f.filament_mm - 3.0).abs() < 1e-9, "{}", f.filament_mm);
        assert_eq!(f.height_mm, 0.4);
        assert_eq!(f.retractions, 1);
        assert_eq!(f.layer_stats[0].long_travels, 1);
    }

    #[test]
    fn flow_is_reported_per_layer_when_a_ceiling_is_given() {
        let f = analyze(SAMPLE, &Extruder::default(), Some(&FlowCeiling::flat(3.0)));
        let flow = f.flow.expect("ceiling supplied");
        assert!(flow.has_violations());
        assert!(f.layer_stats.iter().any(|l| l.max_flow_mm3_s > 0.0));
    }

    #[test]
    fn json_is_small_enough_to_send_to_a_model() {
        let f = analyze(SAMPLE, &Extruder::default(), Some(&FlowCeiling::flat(3.0)));
        let json = f.to_json();
        assert!(json.len() < 4096, "{} bytes", json.len());
        assert!(json.contains("\"max_flow_mm3_s\""));
        assert!(
            !json.contains("by_feature") && !json.contains("unsupported"),
            "a file with no slicer comments claims nothing about features"
        );
    }

    #[test]
    fn two_travel_moves_in_a_row_are_one_trip() {
        let prog = "G90\nG92 E0\nG1 X10 E1 F600\nG1 X30\nG1 X50\n";
        let f = analyze(prog, &Extruder::default(), None);
        assert_eq!(f.travel.count, 1);
        assert!((f.median_travel_mm - 40.0).abs() < 1e-9);
        assert_eq!(f.travel.unretracted_count, 1, "and nothing pulled it back");
    }

    #[test]
    fn empty_program_does_not_panic() {
        let f = analyze("", &Extruder::default(), Some(&FlowCeiling::flat(3.0)));
        assert_eq!(f.layers, 0);
        assert_eq!(f.median_travel_mm, 0.0);
        assert!(!f.flow.unwrap().has_violations());
    }

    /// Two 20 mm squares 150 mm apart, sliced the way OrcaSlicer writes it.
    fn two_parts() -> String {
        let mut g = String::from("M83\nG90\nSET_PRESSURE_ADVANCE ADVANCE=0.015\n");
        for layer in 0..3 {
            let z = 0.2 * (layer + 1) as f64;
            g.push_str(&format!(";LAYER_CHANGE\n;Z:{z:.1}\nG1 Z{z:.1} F600\n"));
            for (name, x0) in [("A", 10.0), ("B", 160.0)] {
                g.push_str(&format!("EXCLUDE_OBJECT_START NAME={name}\n"));
                g.push_str("SET_VELOCITY_LIMIT ACCEL=5000\n");
                g.push_str(&format!("G1 X{x0} Y10 F24000\nG1 E1.2 F1800\n"));
                g.push_str(";TYPE:Outer wall\n;WIDTH:0.6\nG1 F12000\n");
                for (x, y) in [(20.0, 0.0), (20.0, 20.0), (0.0, 20.0), (0.0, 0.0)] {
                    g.push_str(&format!("G1 X{} Y{} E0.8\n", x0 + x, 10.0 + y));
                }
                g.push_str("G1 E-1.2 F1800\n");
                g.push_str(&format!("EXCLUDE_OBJECT_END NAME={name}\n"));
            }
        }
        g
    }

    #[test]
    fn features_objects_and_trips_come_from_the_slicer_comments() {
        let f = analyze(&two_parts(), &Extruder::default(), None);
        assert!(f.annotated && f.layer_markers);
        assert_eq!(f.layers, 3);
        assert_eq!(f.objects, vec!["A".to_string(), "B".to_string()]);
        let wall = f.feature(Feature::OuterWall).expect("labelled");
        assert_eq!(wall.speed_mm_s, 200.0, "the bare G1 F12000 set the speed");
        assert!((wall.length_mm - 480.0).abs() < 1e-6, "{}", wall.length_mm);
        assert_eq!(wall.pieces, 6);
        // 0.8 mm of filament over 20 mm at 200 mm/s.
        assert!(
            (wall.flow_mm3_s - 19.25).abs() < 0.26,
            "{}",
            wall.flow_mm3_s
        );
        // 24 moves of 0.8 mm, plus the first 1.2 mm push, which had nothing to
        // recover and so is plastic. The five pushes after a retraction are not.
        assert!((f.filament_mm - 20.4).abs() < 1e-6, "{}", f.filament_mm);

        let between = f.travel.between_objects.as_ref().expect("two objects");
        assert_eq!(between.count, 5, "A to B three times, B to A twice");
        assert!((between.shortest_mm - 150.0).abs() < 1e-6);
        assert_eq!(between.unretracted, 0);
        assert_eq!(f.retraction.typical_mm, Some(1.2));
        assert!((f.retraction.share_of_trips - 1.0).abs() < 1e-9);
    }

    #[test]
    fn runtime_commands_are_counted_not_listed() {
        let f = analyze(&two_parts(), &Extruder::default(), None);
        let accel = f.runtime_command("SET_VELOCITY_LIMIT").expect("seen");
        assert_eq!(accel.count, 6);
        assert_eq!(accel.params[0].name, "ACCEL");
        assert_eq!(accel.params[0].count, 6, "once per object per layer");
        assert_eq!(accel.params[0].max, 5000.0);
        let pa = f.runtime_command("SET_PRESSURE_ADVANCE").expect("seen");
        assert_eq!(pa.count, 1);
        assert_eq!(pa.params[0].first, 0.015);
    }

    /// A 30 mm square shell with nothing inside it, then a solid layer across.
    fn lid_over_a_hollow(infill: bool) -> String {
        let mut g = String::from("M83\nG90\n");
        let square = |g: &mut String| {
            g.push_str(";TYPE:Outer wall\n;WIDTH:0.6\nG1 X0 Y0 F24000\nG1 F6000\n");
            for (x, y) in [(30, 0), (30, 30), (0, 30), (0, 0)] {
                g.push_str(&format!("G1 X{x} Y{y} E1\n"));
            }
        };
        g.push_str(";LAYER_CHANGE\n;Z:0.2\nG1 Z0.2 F600\n");
        square(&mut g);
        if infill {
            g.push_str(";TYPE:Sparse infill\n;WIDTH:0.6\n");
            for y in 1..30 {
                g.push_str(&format!("G1 X0.5 Y{y} F24000\nG1 X29.5 Y{y} E1 F6000\n"));
            }
        }
        g.push_str(";LAYER_CHANGE\n;Z:0.4\nG1 Z0.4 F600\n");
        square(&mut g);
        g.push_str(";TYPE:Internal solid infill\n;WIDTH:0.6\n");
        for y in (1..30).step_by(2) {
            g.push_str(&format!("G1 X0.5 Y{y} F24000\nG1 X29.5 Y{y} E1 F12000\n"));
        }
        g
    }

    #[test]
    fn a_solid_layer_over_a_hollow_is_measured_in_millimetres() {
        let f = analyze(&lid_over_a_hollow(false), &Extruder::default(), None);
        let u = f.unsupported.expect("annotated");
        assert_eq!(u.layers_checked, 1);
        assert!(u.complete);
        let row = &u.solid[0];
        assert_eq!(row.feature, Feature::SolidInfill);
        assert_eq!(row.layer, 1);
        assert!((row.z_mm - 0.4).abs() < 1e-9);
        assert_eq!(row.speed_mm_s, 200.0);
        // 15 lines of 29 mm; all but the ends, which rest on the wall below.
        assert!((row.length_mm - 435.0).abs() < 1e-6, "{}", row.length_mm);
        assert!(row.over_air_mm > 0.9 * row.length_mm, "{}", row.over_air_mm);
        assert!(row.longest_span_mm > 27.0, "{}", row.longest_span_mm);
    }

    #[test]
    fn the_same_layer_over_infill_is_not_in_the_air() {
        let f = analyze(&lid_over_a_hollow(true), &Extruder::default(), None);
        let u = f.unsupported.expect("annotated");
        assert!(
            u.solid_over_air_mm < 0.05 * u.solid_mm,
            "{} of {} mm",
            u.solid_over_air_mm,
            u.solid_mm
        );
        assert!(u.longest_solid_span_mm < 1.0, "{}", u.longest_solid_span_mm);
    }

    #[test]
    fn a_second_object_started_from_the_bed_is_not_held_against_the_first() {
        // Printed one object at a time: the second starts again at Z 0.2, far
        // from the first. Its first layer is on the bed, not over nothing.
        let mut g = lid_over_a_hollow(true);
        g.push_str(
            ";LAYER_CHANGE\n;Z:0.2\nG1 Z0.2 F600\n;TYPE:Internal solid infill\n;WIDTH:0.6\n",
        );
        g.push_str("G1 X200 Y200 F24000\nG1 X230 Y200 E1 F6000\n");
        let f = analyze(&g, &Extruder::default(), None);
        let u = f.unsupported.expect("annotated");
        assert!(u.longest_solid_span_mm < 1.0, "{}", u.longest_solid_span_mm);
    }

    #[test]
    fn a_trip_across_a_wall_is_counted_and_a_trip_along_the_inside_is_not() {
        let mut g = String::from("M83\nG90\n;LAYER_CHANGE\n;Z:0.2\nG1 Z0.2 F600\n");
        g.push_str(";TYPE:Outer wall\n;WIDTH:0.6\nG1 X0 Y0 F24000\nG1 F6000\n");
        for (x, y) in [(30, 0), (30, 30), (0, 30), (0, 0)] {
            g.push_str(&format!("G1 X{x} Y{y} E1\n"));
        }
        g.push_str(";TYPE:Sparse infill\n;WIDTH:0.6\n");
        // Inside the square: start at the middle, print, hop within the walls.
        g.push_str(
            "G1 X5 Y15 F24000\nG1 X10 Y15 E1 F6000\nG1 X20 Y15 F24000\nG1 X25 Y15 E1 F6000\n",
        );
        // Straight out through the wall to a second island, unretracted.
        g.push_str("G1 X60 Y15 F24000\nG1 X65 Y15 E1 F6000\n");
        let f = analyze(&g, &Extruder::default(), None);
        let w = f.visible_wall.expect("annotated");
        assert_eq!(w.crossings, 1, "{w:?}");
        assert_eq!(w.crossings_unretracted, 1);
        assert_eq!(w.layers_crossed, 1);
        assert_eq!(w.pieces, 1);
    }

    #[test]
    fn braking_hard_on_a_wall_is_counted() {
        let prog = "M83\nG90\n;LAYER_CHANGE\n;Z:0.2\n;TYPE:Outer wall\nG1 X50 E1 F12000\nG1 X60 E0.2 F2400\nG1 X110 E1 F12000\nG1 X120 E0.2 F9000\n";
        let f = analyze(prog, &Extruder::default(), None);
        let w = f.visible_wall.expect("annotated");
        assert_eq!(w.hard_brakes, 1, "200 to 40 is a brake; 200 to 150 is not");
    }

    #[test]
    fn gap_fill_is_counted_in_pieces() {
        let mut g = String::from("M83\nG90\n;LAYER_CHANGE\n;Z:0.2\n;TYPE:Outer wall\nG1 X100 E5 F6000\n;TYPE:Gap infill\n");
        for i in 0..5 {
            let x = 10.0 * f64::from(i);
            g.push_str(&format!(
                "G1 X{x} Y5 F24000\nG1 X{} Y5 E0.05 F6000\n",
                x + 1.5
            ));
        }
        let f = analyze(&g, &Extruder::default(), None);
        let gap = f.gap_fill.expect("the file has gap fill");
        assert_eq!(gap.pieces, 5);
        assert_eq!(gap.short_pieces, 5);
        assert!((gap.median_piece_mm - 1.5).abs() < 1e-9);
        assert!(gap.share_of_plastic > 0.0 && gap.share_of_plastic < 0.1);
    }

    #[test]
    fn the_move_up_into_a_new_layer_is_not_a_hop() {
        // Cura marks a layer with no Z beside the marker, and the move to the
        // next layer's first line carries the new Z. Nothing here is lifted.
        let cura = ";LAYER:0\nM83\nG0 X0 Y0 Z0.2 F6000\nG1 X10 E1 F600\nG0 X40 F6000\nG1 X50 E1 F600\n;LAYER:1\nG0 X40 Y0 Z0.4 F6000\nG1 X50 E1 F600\nG0 X0 F6000\nG1 X10 E1 F600\n";
        let f = analyze(cura, &Extruder::default(), None);
        assert_eq!(f.layers, 2);
        assert_eq!(f.travel.count, 3);
        assert_eq!(f.travel.hopped, 0, "{:?}", f.travel);
        // Lift, travel, come back down, print: that is one, and the trip made
        // on the layer after it is not.
        let hop = "M83\n;LAYER_CHANGE\n;Z:0.2\nG1 Z0.2 F600\nG1 X10 E1 F600\nG1 Z0.6\nG1 X50 F6000\nG1 Z0.2\nG1 X60 E1 F600\nG1 X90 F6000\nG1 X100 E1 F600\n";
        let f = analyze(hop, &Extruder::default(), None);
        assert_eq!(f.travel.count, 2);
        assert_eq!(f.travel.hopped, 1, "{:?}", f.travel);
        // A wall that starts low, on a scarf seam: the nozzle travels at the
        // layer's height and comes down to it. Not a lift either.
        let scarf = "M83\n;LAYER_CHANGE\n;Z:0.4\nG1 Z0.4 F600\nG1 X10 E1 F600\nG1 X50 F6000\nG1 Z0.25\nG1 X60 Z0.3 E0.5 F600\n";
        let f = analyze(scarf, &Extruder::default(), None);
        assert_eq!(f.travel.count, 1);
        assert_eq!(f.travel.hopped, 0, "{:?}", f.travel);
        // Lifting away at the end of the program is not a hop between lines.
        let park = "M83\n;LAYER_CHANGE\n;Z:0.2\nG1 Z0.2 F600\nG1 X10 E1 F600\nG1 X50 F6000\nG1 X60 E1 F600\nG1 Z10\nG1 X0 Y200 F6000\n";
        let f = analyze(park, &Extruder::default(), None);
        assert_eq!(f.travel.hopped, 0, "{:?}", f.travel);
        // A lift that carries on into the next layer is still a lift.
        let both = "M83\n;LAYER_CHANGE\n;Z:0.2\nG1 Z0.2 F600\nG1 X10 E1 F600\n;LAYER_CHANGE\n;Z:0.4\nG1 Z0.8\nG1 X50 F6000\nG1 Z0.4\nG1 X60 E1 F600\n";
        let f = analyze(both, &Extruder::default(), None);
        assert_eq!(f.travel.hopped, 1, "{:?}", f.travel);
    }
}
