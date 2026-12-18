//! Layer A: images in, millimetres out.
//!
//! Two rules govern this crate, and they are the reason it exists:
//!
//! 1. **Nothing leaves here without units and an uncertainty.** A detector that
//!    returns "the corners look rounded" is a rumour; one that returns
//!    `0.42 ± 0.03 mm` is a measurement.
//! 2. **No vision backend lives here.** OpenCV bindings are heavy, opinionated,
//!    and untestable without a camera. They belong in a separate crate that
//!    implements [`PhysicalMeasure`], so the core stays buildable anywhere and
//!    every consumer can be tested against [`MockMeasure`].

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors a measurement can fail with. Note the last variant: an uncalibrated
/// camera is not "no data", it is a different problem with a different fix.
#[derive(Debug, Error)]
pub enum MeasureError {
    /// The image could not be read or decoded.
    #[error("image unreadable: {0}")]
    Image(String),
    /// The calibration target was not visible in this frame.
    #[error("no calibration target in frame")]
    TargetNotFound,
    /// `calibration.json` is missing or its `verified_against_control` is stale.
    #[error("camera {0} is not calibrated")]
    NotCalibrated(String),
    /// The detector ran but the feature it measures is absent from this artifact.
    #[error("feature absent: {0}")]
    FeatureAbsent(String),
}

/// A camera mount's calibration: pixels to millimetres, plus the reference
/// patches that make colour measurements comparable across sessions.
///
/// One of these per *physical mount*, verified against the control artifact. A
/// measurement whose `Scale` is stale must report a large uncertainty rather
/// than a confident wrong number.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Scale {
    /// Which camera, matching `data/calibration/<camera>.json`.
    pub camera: String,
    /// Pixels per millimetre at the bed plane. Use the full homography when
    /// height matters; this scalar is the first-order approximation.
    pub px_per_mm_at_bed: f64,
    /// Date the last control verification passed, `YYYY-MM-DD`.
    pub last_verified: String,
    /// Maximum dimensional error tolerated by the verifier, percent.
    pub max_error_pct: f64,
}

impl Scale {
    /// Convert a pixel length to millimetres.
    #[must_use]
    pub fn mm(&self, px: f64) -> f64 {
        px / self.px_per_mm_at_bed
    }

    /// Convert millimetres to pixels, for drawing expected geometry over a photo.
    #[must_use]
    pub fn px(&self, mm: f64) -> f64 {
        mm * self.px_per_mm_at_bed
    }

    /// Refuse to produce measurements from a calibration nobody has checked.
    ///
    /// `today` is `YYYY-MM-DD`; the comparison is lexical, which is exactly what
    /// ISO dates are for.
    #[must_use]
    pub fn within_days_of(&self, today: &str, days: i32) -> bool {
        // Cheap date window: compare the day-of-year ordinal. Deliberately
        // conservative — it ignores calendar subtleties in the safe direction.
        fn ordinal(d: &str) -> Option<i64> {
            let mut it = d.split('-');
            let y: i64 = it.next()?.parse().ok()?;
            let m: i64 = it.next()?.parse().ok()?;
            let day: i64 = it.next()?.parse().ok()?;
            Some(y * 372 + m * 31 + day)
        }
        match (ordinal(&self.last_verified), ordinal(today)) {
            (Some(a), Some(b)) => (b - a).abs() <= i64::from(days),
            _ => false,
        }
    }
}

/// A single number with units, an uncertainty, and a provenance trail.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Measurement {
    /// Metric id, e.g. `line_width_mm`, `corner_radius_mm`, `string_area_mm2`.
    pub metric: String,
    /// Value in the metric's own units (all of ours are mm-derived).
    pub value: f64,
    /// One sigma, same units. `f64::INFINITY` means "unusable", see [`Measurement::usable`].
    pub uncertainty: f64,
    /// Where along Z this was taken, mm. The link between a defect and a layer.
    pub z_mm: Option<f64>,
    /// Detector id including its version, so a re-run is distinguishable from a
    /// restatement: `linewidth_strip@1`.
    pub detector: String,
}

impl Measurement {
    /// Build a measurement, rejecting NaN rather than propagating it downstream.
    #[must_use]
    pub fn new(metric: &str, value: f64, uncertainty: f64, detector: &str) -> Option<Self> {
        if !value.is_finite() || !uncertainty.is_finite() || uncertainty < 0.0 {
            return None;
        }
        Some(Self {
            metric: metric.to_string(),
            value,
            uncertainty,
            z_mm: None,
            detector: detector.to_string(),
        })
    }

    /// Tag the Z this came from (see the localizers in [`crate::profile`]).
    #[must_use]
    pub fn at_z(mut self, z_mm: f64) -> Self {
        self.z_mm = Some(z_mm);
        self
    }

    /// A measurement from an uncalibrated camera carries infinite uncertainty and
    /// must never accept a parameter change.
    #[must_use]
    pub fn usable(&self) -> bool {
        self.uncertainty.is_finite() && self.uncertainty >= 0.0
    }

    /// `true` if `self` is better than `other` by more than `threshold` and by
    /// more than twice the combined uncertainty, given that lower is better.
    #[must_use]
    pub fn beats(&self, other: &Measurement, threshold: f64) -> bool {
        let combined =
            (self.uncertainty * self.uncertainty + other.uncertainty * other.uncertainty).sqrt();
        (other.value - self.value) > threshold.max(2.0 * combined)
    }
}

/// A frame plus the metadata a detector needs to trust it.
#[derive(Debug, Clone)]
pub struct Frame {
    /// Path or object key; the bytes are the backend's problem.
    pub uri: String,
    /// Which view this is, since detectors are view-specific.
    pub view: View,
    /// Exposure. A detector that ignores this is measuring the sun.
    pub exposure: Option<f64>,
}

/// The fixed viewpoints the artifacts are designed to be read from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum View {
    /// Straight down at the bed. Footprint, corners, top surface, strings.
    Top,
    /// Level with the bed, from outside. Layer lines, Z defects, warping.
    Side,
    /// Angled macro of one wall. Line width, layer adhesion.
    Macro,
    /// Backlit, for transmitted-light string detection.
    Backlit,
}

/// Anything that can turn a frame into numbers.
///
/// Implementations must be pure functions of `(frame, scale)`: the same photo
/// must always give the same number, or the ledger is worthless.
pub trait PhysicalMeasure {
    /// Detector ids this backend can run.
    fn detectors(&self) -> Vec<&'static str>;

    /// Run one detector against one frame.
    fn measure(
        &self,
        frame: &Frame,
        scale: &Scale,
        detector: &str,
    ) -> Result<Vec<Measurement>, MeasureError>;
}

/// A deterministic stand-in that returns scripted numbers, so `pl-loop` and
/// `pl-causal` can be tested without a printer, a camera, or a filament spool.
#[derive(Debug, Default, Clone)]
pub struct MockMeasure {
    /// Scripted results keyed by detector id.
    pub scripted: std::collections::BTreeMap<String, Vec<Measurement>>,
}

impl PhysicalMeasure for MockMeasure {
    fn detectors(&self) -> Vec<&'static str> {
        vec!["mock"]
    }

    fn measure(
        &self,
        frame: &Frame,
        _scale: &Scale,
        detector: &str,
    ) -> Result<Vec<Measurement>, MeasureError> {
        self.scripted
            .get(detector)
            .cloned()
            .ok_or_else(|| MeasureError::FeatureAbsent(detector.to_string()))
            .inspect(|_| {
                // Frames are only echoed so tests can assert the right view was used.
                let _ = frame.view;
            })
    }
}

/// Per-layer profiles: the localizer. See `docs/MEASUREMENT.md`.
///
/// A side view of a print is a periodic signal whose frequency *is* the layer
/// height; a phase discontinuity is a layer shift and its position is the Z of
/// the defect. That conversion — pixel row to millimetre Z to layer index to
/// G-code byte range — is the step that makes every other diagnosis tractable,
/// which is why it lives in Layer A and not in a prompt.
pub mod profile {

    /// A vertical slice of a side view, reduced to one brightness per pixel row.
    #[derive(Debug, Clone)]
    pub struct ColumnProfile {
        /// Brightness per row, top of image first.
        pub rows: Vec<f64>,
        /// Millimetres of Z covered by the whole profile.
        pub span_mm: f64,
    }

    impl ColumnProfile {
        /// Nominal layer height implied by the signal's dominant period, by
        /// zero-crossing counting of the mean-subtracted signal.
        ///
        /// A real implementation uses an FFT over several columns; this is the
        /// same idea, cheap enough to unit test and honest about its limits.
        #[must_use]
        pub fn layer_height_mm(&self) -> Option<f64> {
            if self.rows.len() < 4 || self.span_mm <= 0.0 {
                return None;
            }
            let mean = self.rows.iter().sum::<f64>() / self.rows.len() as f64;
            let mut crossings = 0usize;
            for w in self.rows.windows(2) {
                let (a, b) = (w[0] - mean, w[1] - mean);
                if (a < 0.0 && b >= 0.0) || (a > 0.0 && b <= 0.0) {
                    crossings += 1;
                }
            }
            if crossings < 2 {
                return None;
            }
            let period_px = self.rows.len() as f64 / (crossings as f64 / 2.0);
            Some(period_px * self.span_mm / self.rows.len() as f64)
        }

        /// Row index of the largest discontinuity in row-to-row phase — the
        /// candidate layer shift, in millimetres of Z.
        #[must_use]
        pub fn shift_z_mm(&self) -> Option<f64> {
            if self.rows.len() < 3 {
                return None;
            }
            let h = self.span_mm / self.rows.len() as f64;
            (1..self.rows.len())
                .map(|i| (i, (self.rows[i] - self.rows[i - 1]).abs()))
                .max_by(|(_, a), (_, b)| a.total_cmp(b))
                .map(|(i, _)| i as f64 * h)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile::ColumnProfile;

    fn scale() -> Scale {
        Scale {
            camera: "bed-cam-1".into(),
            px_per_mm_at_bed: 4.0,
            last_verified: "2026-12-17".into(),
            max_error_pct: 0.5,
        }
    }

    #[test]
    fn pixels_become_millimetres_and_back() {
        let s = scale();
        assert!((s.mm(40.0) - 10.0).abs() < 1e-9);
        assert!((s.px(10.0) - 40.0).abs() < 1e-9);
    }

    #[test]
    fn nan_measurements_are_rejected_not_propagated() {
        assert!(Measurement::new("line_width_mm", f64::NAN, 0.01, "d@1").is_none());
        assert!(Measurement::new("line_width_mm", 0.4, -1.0, "d@1").is_none());
        assert!(Measurement::new("line_width_mm", 0.4, 0.01, "d@1").is_some());
    }

    #[test]
    fn infinite_uncertainty_is_not_usable() {
        let m = Measurement {
            metric: "x".into(),
            value: 1.0,
            uncertainty: f64::INFINITY,
            z_mm: None,
            detector: "d@1".into(),
        };
        assert!(!m.usable());
    }

    #[test]
    fn a_win_must_clear_both_the_threshold_and_the_noise() {
        let good = Measurement::new("line_width_error", 0.005, 0.002, "d@1").unwrap();
        let bad = Measurement::new("line_width_error", 0.020, 0.002, "d@1").unwrap();
        assert!(good.beats(&bad, 0.01));
        // Within noise of each other: not an improvement, however nice it looks.
        let marginal = Measurement::new("line_width_error", 0.014, 0.004, "d@1").unwrap();
        assert!(!marginal.beats(&bad, 0.001));
    }

    #[test]
    fn stale_calibration_fails_closed() {
        let s = scale();
        assert!(s.within_days_of("2026-12-18", 7));
        assert!(!s.within_days_of("2027-03-01", 7));
        assert!(!s.within_days_of("not a date", 7));
    }

    #[test]
    fn a_periodic_side_profile_reports_its_layer_height() {
        // 40 rows over 8 mm = 0.2 mm per row. One bright/dark pair per layer,
        // so two rows per layer is the 0.4 mm we are asking it to recover.
        let rows: Vec<f64> = (0..40)
            .map(|i| if i % 2 == 0 { 200.0 } else { 60.0 })
            .collect();
        let p = ColumnProfile { rows, span_mm: 8.0 };
        let h = p.layer_height_mm().expect("periodic");
        assert!(h > 0.3 && h < 0.5, "got {h}");
    }

    #[test]
    fn a_step_in_the_profile_localizes_the_defect_in_z() {
        let mut rows = vec![100.0; 100];
        for r in rows.iter_mut().skip(70) {
            *r = 10.0;
        }
        let p = ColumnProfile {
            rows,
            span_mm: 20.0,
        };
        let z = p.shift_z_mm().expect("one row dominates");
        assert!(z > 13.5 && z < 14.5, "got {z}");
    }

    #[test]
    fn mock_reports_absent_features_instead_of_inventing_numbers() {
        let m = MockMeasure::default();
        let f = Frame {
            uri: "x.jpg".into(),
            view: View::Top,
            exposure: None,
        };
        assert!(matches!(
            m.measure(&f, &scale(), "nope@1"),
            Err(MeasureError::FeatureAbsent(_))
        ));
    }
}
