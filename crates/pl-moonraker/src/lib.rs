//! Typed builders for Moonraker's JSON-RPC API, with the transport injected.
//!
//! Why no HTTP client here: the loop's correctness does not depend on the
//! network, and keeping this crate transport-free means the whole controller can
//! be unit-tested against a recorder instead of a live printer. Plug `reqwest`
//! (or `ureq`) into [`Transport`] at the binary's edge.
//!
//! The important thing this crate encodes is *which knobs are runtime*. Anything
//! reachable by `SET_PRESSURE_ADVANCE`, `SET_RETRACTION`, `SET_VELOCITY_LIMIT`,
//! `M106` or `M104` can be swept within one print and one G-code file — no
//! re-slice, no second uncontrolled variable. `Tunable` enumerates exactly those.

use serde::Serialize;
use serde_json::{json, Value};
use thiserror::Error;

/// Errors building or interpreting a Moonraker call.
#[derive(Debug, Error)]
pub enum Error {
    /// Moonraker answered with an `error` member.
    #[error("moonraker error {code}: {message}")]
    Rpc {
        /// JSON-RPC error code.
        code: i64,
        /// Human-readable message from Moonraker.
        message: String,
    },
    /// The reply was well-formed JSON but not the shape we expected.
    #[error("unexpected response shape, expected {0}")]
    Shape(&'static str),
    /// Transport failure, as reported by whatever implements [`Transport`].
    #[error("transport: {0}")]
    Transport(String),
}

/// A runtime-tunable parameter: reachable without re-slicing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub enum Tunable {
    /// `SET_PRESSURE_ADVANCE ADVANCE=` — corner overshoot and pinch-in.
    PressureAdvance,
    /// `SET_RETRACTION RETRACT_LENGTH=` / `RETRACT_SPEED=` — strings and blobs.
    RetractionLength,
    /// `SET_RETRACTION RETRACT_SPEED=`.
    RetractionSpeed,
    /// `SET_VELOCITY_LIMIT VELOCITY=` — top speed.
    Velocity,
    /// `SET_VELOCITY_LIMIT ACCEL=` — ringing and shift.
    Accel,
    /// `SET_VELOCITY_LIMIT SQUARE_CORNER_VELOCITY=` — cornering, and a classic
    /// layer-shift cause when set too high.
    SquareCornerVelocity,
    /// Part-cooling fan 0..1.
    Fan,
    /// Hotend target.
    ExtruderTemp,
    /// Bed target.
    BedTemp,
    /// `M220 S=` speed factor. Scales feedrate but not extrusion, so it is a
    /// speed-vs-flow experiment, not a pure speed experiment. Never use it as a
    /// stand-in for a slicer speed change.
    SpeedFactor,
}

impl Tunable {
    /// The script that applies `value`, in Klipper's own units.
    #[must_use]
    pub fn script(self, value: f64) -> String {
        match self {
            Self::PressureAdvance => format!("SET_PRESSURE_ADVANCE ADVANCE={value:.4}"),
            Self::RetractionLength => format!("SET_RETRACTION RETRACT_LENGTH={value:.2}"),
            Self::RetractionSpeed => format!("SET_RETRACTION RETRACT_SPEED={value:.1}"),
            Self::Velocity => format!("SET_VELOCITY_LIMIT VELOCITY={value:.1}"),
            Self::Accel => format!("SET_VELOCITY_LIMIT ACCEL={value:.0}"),
            Self::SquareCornerVelocity => {
                format!("SET_VELOCITY_LIMIT SQUARE_CORNER_VELOCITY={value:.1}")
            }
            // `M106` drives the part-cooling `[fan]` on every Klipper config;
            // `SET_FAN_SPEED` only reaches a `[fan_generic]`, which the part
            // fan is not.
            Self::Fan => format!("M106 S{:.0}", (value.clamp(0.0, 1.0) * 255.0).round()),
            Self::ExtruderTemp => format!("M104 S{value:.0}"),
            Self::BedTemp => format!("M140 S{value:.0}"),
            Self::SpeedFactor => format!("M220 S{:.0}", value * 100.0),
        }
    }

    /// The command and argument a slicer would use to set this knob in a file.
    ///
    /// A value typed at the console lasts until the file sets the same knob
    /// again. A file that sets acceleration on every feature overwrites a
    /// typed `SET_VELOCITY_LIMIT ACCEL=` within a second, so before offering a
    /// runtime test the caller has to look for this pair in the program.
    #[must_use]
    pub fn command(self) -> (&'static str, &'static str) {
        match self {
            Self::PressureAdvance => ("SET_PRESSURE_ADVANCE", "ADVANCE"),
            Self::RetractionLength => ("SET_RETRACTION", "RETRACT_LENGTH"),
            Self::RetractionSpeed => ("SET_RETRACTION", "RETRACT_SPEED"),
            Self::Velocity => ("SET_VELOCITY_LIMIT", "VELOCITY"),
            Self::Accel => ("SET_VELOCITY_LIMIT", "ACCEL"),
            Self::SquareCornerVelocity => ("SET_VELOCITY_LIMIT", "SQUARE_CORNER_VELOCITY"),
            Self::Fan => ("M106", "S"),
            Self::ExtruderTemp => ("M104", "S"),
            Self::BedTemp => ("M140", "S"),
            Self::SpeedFactor => ("M220", "S"),
        }
    }

    /// Whether this knob can be swept *inside* one file. Everything here can;
    /// the method exists because the next knobs added (line width, perimeters,
    /// seam position, baked speeds) cannot, and the loop must know which is which
    /// before it proposes a one-print dose-response curve.
    #[must_use]
    pub fn sweepable_in_one_print(self) -> bool {
        !matches!(self, Self::SpeedFactor)
    }
}

/// A request the loop can issue.
#[derive(Debug, Clone, Serialize)]
pub enum Request {
    /// Start a file already uploaded to the printer.
    PrintStart {
        /// Path relative to the gcodes directory.
        filename: String,
    },
    /// Pause the current job.
    PrintPause,
    /// Resume the current job.
    PrintResume,
    /// Cancel the current job — also the failure-detection abort path.
    PrintCancel,
    /// Run one script line.
    Gcode {
        /// The script, verbatim.
        script: String,
    },
    /// Query named printer objects.
    Query {
        /// Object names, e.g. `extruder`, `gcode_move`, `toolhead`.
        objects: Vec<String>,
    },
    /// Apply a runtime tune.
    Tune {
        /// Which knob.
        param: Tunable,
        /// New value, in Klipper units.
        value: f64,
    },
}

impl Request {
    /// The JSON-RPC `method` member.
    #[must_use]
    pub fn method(&self) -> &'static str {
        match self {
            Self::PrintStart { .. } => "printer.print.start",
            Self::PrintPause => "printer.print.pause",
            Self::PrintResume => "printer.print.resume",
            Self::PrintCancel => "printer.print.cancel",
            Self::Gcode { .. } => "printer.gcode.script",
            Self::Query { .. } => "printer.objects.query",
            Self::Tune { .. } => "printer.gcode.script",
        }
    }

    /// The JSON-RPC `params` member.
    #[must_use]
    pub fn params(&self) -> Value {
        match self {
            Self::PrintStart { filename } => json!({ "filename": filename }),
            Self::PrintPause | Self::PrintResume | Self::PrintCancel => json!({}),
            Self::Gcode { script } => json!({ "script": script }),
            Self::Tune { param, value } => json!({ "script": param.script(*value) }),
            Self::Query { objects } => json!({
                "objects": objects.iter().map(|o| (o.clone(), Value::Null)).collect::<Value>()
            }),
        }
    }

    /// The equivalent REST path, for callers that prefer HTTP over the socket.
    ///
    /// Note `server.files.upload` is multipart and cannot be expressed as
    /// JSON-RPC at all; upload through `POST /server/files/upload`.
    #[must_use]
    pub fn rest_path(&self) -> &'static str {
        match self {
            Self::PrintStart { .. } => "/printer/print/start",
            Self::PrintPause => "/printer/print/pause",
            Self::PrintResume => "/printer/print/resume",
            Self::PrintCancel => "/printer/print/cancel",
            Self::Gcode { .. } | Self::Tune { .. } => "/printer/gcode/script",
            Self::Query { .. } => "/printer/objects/query",
        }
    }

    /// Turn a Moonraker reply into the payload, or a typed error.
    ///
    /// `"error": null` is a success: some servers include the key always, and
    /// reading presence as failure would make every call look broken.
    pub fn parse_response(reply: &Value) -> Result<Value, Error> {
        if let Some(err) = reply.get("error").filter(|e| !e.is_null()) {
            return Err(Error::Rpc {
                code: err.get("code").and_then(Value::as_i64).unwrap_or(-1),
                message: err
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string(),
            });
        }
        reply.get("result").cloned().ok_or(Error::Shape("result"))
    }
}

/// The injected transport. Implement this with `reqwest`, `ureq`, or a recorder.
pub trait Transport {
    /// Send one request and return the parsed reply envelope.
    fn call(&self, req: &Request) -> Result<Value, Error>;
}

/// A [`Transport`] that records requests and replays canned replies, so the
/// controller's tests assert on what it *would* have sent.
#[derive(Debug, Default)]
pub struct Recorder {
    /// Every request issued so far, in order.
    pub sent: std::cell::RefCell<Vec<Request>>,
    /// Replies to hand back, FIFO; falls back to `{"result":{}}`.
    pub replies: std::cell::RefCell<std::collections::VecDeque<Value>>,
}

impl Transport for Recorder {
    fn call(&self, req: &Request) -> Result<Value, Error> {
        self.sent.borrow_mut().push(req.clone());
        let reply = self
            .replies
            .borrow_mut()
            .pop_front()
            .unwrap_or_else(|| json!({ "result": {} }));
        Request::parse_response(&reply)
    }
}

impl Recorder {
    /// Queue a raw envelope to be returned by the next call.
    pub fn queue(&mut self, reply: Value) {
        self.replies.borrow_mut().push_back(reply);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runtime_tunes_need_no_re_slice() {
        assert_eq!(
            Tunable::PressureAdvance.script(0.0425),
            "SET_PRESSURE_ADVANCE ADVANCE=0.0425"
        );
        assert_eq!(
            Tunable::Accel.script(15000.0),
            "SET_VELOCITY_LIMIT ACCEL=15000"
        );
        assert_eq!(Tunable::SpeedFactor.script(1.05), "M220 S105");
        assert_eq!(Tunable::Fan.script(0.5), "M106 S128", "half of 255");
        assert_eq!(Tunable::Fan.script(7.0), "M106 S255", "a fraction, clamped");
        assert_eq!(
            Tunable::Accel.command(),
            ("SET_VELOCITY_LIMIT", "ACCEL"),
            "the pair to look for in a file that might overwrite it"
        );
        assert!(!Tunable::SpeedFactor.sweepable_in_one_print());
        assert!(Tunable::RetractionLength.sweepable_in_one_print());
    }

    #[test]
    fn tune_wraps_as_a_gcode_script() {
        let r = Request::Tune {
            param: Tunable::SquareCornerVelocity,
            value: 4.5,
        };
        assert_eq!(r.method(), "printer.gcode.script");
        assert_eq!(r.rest_path(), "/printer/gcode/script");
        assert_eq!(
            r.params()["script"],
            "SET_VELOCITY_LIMIT SQUARE_CORNER_VELOCITY=4.5"
        );
    }

    #[test]
    fn query_builds_the_object_map_moonraker_expects() {
        let r = Request::Query {
            objects: vec!["extruder".into(), "toolhead".into()],
        };
        assert_eq!(r.method(), "printer.objects.query");
        assert!(r.params()["objects"]["extruder"].is_null());
    }

    #[test]
    fn rpc_errors_are_typed_not_stringified() {
        let e = Request::parse_response(
            &json!({"error": {"code": -32601, "message": "Unknown method"}}),
        );
        assert!(matches!(e, Err(Error::Rpc { code: -32601, .. })));
        assert_eq!(
            Request::parse_response(&json!({"result": {"temperature": 200.0}})).unwrap()
                ["temperature"],
            200.0
        );
        assert!(matches!(
            Request::parse_response(&json!({"nope": 1})),
            Err(Error::Shape("result"))
        ));
    }

    #[test]
    fn the_recorder_proves_what_the_loop_would_have_sent() {
        let mut rec = Recorder::default();
        rec.queue(json!({"result": {"status": {"extruder": {"temperature": 205.1}}}}));
        let t: &dyn Transport = &rec;
        let ok = t
            .call(&Request::Tune {
                param: Tunable::ExtruderTemp,
                value: 205.0,
            })
            .is_ok();
        assert!(ok);
        assert_eq!(rec.sent.borrow().len(), 1);
    }

    #[test]
    fn an_error_field_of_null_is_not_an_error() {
        // Some servers include `"error": null` on every successful reply. Reading
        // the key's presence as failure makes a working printer look completely
        // broken, which is far worse than missing one error path.
        let ok = Request::parse_response(&json!({"result": {"state": "ready"}, "error": null}));
        assert!(ok.is_ok(), "{ok:?}");
        assert_eq!(ok.unwrap()["state"], "ready");
        let bad = Request::parse_response(&json!({"error": {"code": -32001, "message": "no"}}));
        assert!(matches!(bad, Err(Error::Rpc { .. })), "{bad:?}");
    }
}
