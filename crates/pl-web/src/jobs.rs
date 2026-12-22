//! Diagnoses that outlive the request that asked for them.
//!
//! A diagnosis takes as long as the model does: a minute or three on a small
//! GPU. A phone does not hold a request open that long — the screen locks, the
//! browser is put to sleep, the connection is dropped, and the answer that was
//! being computed has nowhere to go. So the page does not wait on one request.
//! It starts a job, gets an id back at once, and asks for that id until the job
//! is done; if the page went away in between, it asks again when it comes back.
//!
//! The store is in memory and small on purpose. A finished run is also in the
//! record file, which is where it lives for good.

use pl_diagnose::Stage;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::time::Instant;

/// Jobs kept, finished or not. The oldest finished one goes first.
const KEEP: usize = 32;
/// Finished reports kept for the list of recent runs.
const KEEP_REPORTS: usize = 24;

/// How a job ended, or that it has not.
#[derive(Debug, Clone)]
pub enum Outcome {
    /// Still working.
    Running,
    /// Finished: the report, as the diagnose route would have returned it.
    Done(Value),
    /// Failed: the status the diagnose route would have answered with, and why.
    Failed {
        /// HTTP status.
        status: u16,
        /// The message.
        error: String,
    },
}

/// One run.
#[derive(Debug, Clone)]
pub struct Job {
    /// `job-…`.
    pub id: String,
    /// When it was started.
    pub started: Instant,
    /// How long it took, once it has ended.
    pub took_s: Option<f64>,
    /// Where it has got to.
    pub stage: Option<Stage>,
    /// How many answers the model is being asked for.
    pub samples: usize,
    /// The printer it is about, for the page to say while it waits.
    pub printer: Option<String>,
    /// The file it is about.
    pub file: Option<String>,
    /// How it ended.
    pub outcome: Outcome,
}

impl Job {
    /// The job as the page polls it.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let elapsed = self
            .took_s
            .unwrap_or_else(|| self.started.elapsed().as_secs_f64());
        let mut v = json!({
            "id": self.id,
            "status": match self.outcome {
                Outcome::Running => "running",
                Outcome::Done(_) => "done",
                Outcome::Failed { .. } => "failed",
            },
            "stage": self.stage,
            "samples": self.samples,
            "printer": self.printer,
            "file": self.file,
            "elapsed_s": (elapsed * 10.0).round() / 10.0,
        });
        match &self.outcome {
            Outcome::Done(report) => v["report"] = report.clone(),
            Outcome::Failed { status, error } => {
                v["error"] = json!(error);
                v["http_status"] = json!(status);
            }
            Outcome::Running => {}
        }
        v
    }
}

/// The jobs of this process, and the reports it has produced.
#[derive(Debug, Default)]
pub struct Jobs {
    order: VecDeque<String>,
    by_id: HashMap<String, Job>,
    reports: VecDeque<Value>,
    seq: u64,
}

impl Jobs {
    /// Start tracking a run and return its id.
    pub fn start(
        &mut self,
        printer: Option<String>,
        file: Option<String>,
        samples: usize,
    ) -> String {
        self.seq += 1;
        let ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_millis());
        let id = format!("job-{ms}-{}", self.seq);
        self.by_id.insert(
            id.clone(),
            Job {
                id: id.clone(),
                started: Instant::now(),
                took_s: None,
                stage: None,
                samples,
                printer,
                file,
                outcome: Outcome::Running,
            },
        );
        self.order.push_back(id.clone());
        self.trim();
        id
    }

    /// Forget the oldest finished jobs beyond [`KEEP`]. A running job is never
    /// dropped: someone is waiting for it.
    fn trim(&mut self) {
        while self.order.len() > KEEP {
            let Some(at) = self.order.iter().position(|id| {
                self.by_id
                    .get(id)
                    .is_none_or(|j| !matches!(j.outcome, Outcome::Running))
            }) else {
                break;
            };
            if let Some(id) = self.order.remove(at) {
                self.by_id.remove(&id);
            }
        }
    }

    /// Note where a run has got to.
    pub fn stage(&mut self, id: &str, stage: Stage) {
        if let Some(job) = self.by_id.get_mut(id) {
            job.stage = Some(stage);
        }
    }

    /// Record how a run ended.
    pub fn finish(&mut self, id: &str, outcome: Outcome) {
        if let Outcome::Done(report) = &outcome {
            self.remember(report.clone());
        }
        if let Some(job) = self.by_id.get_mut(id) {
            job.took_s = Some(job.started.elapsed().as_secs_f64());
            job.outcome = outcome;
        }
    }

    /// Keep a finished report for the list of recent runs.
    pub fn remember(&mut self, report: Value) {
        self.reports.push_front(report);
        self.reports.truncate(KEEP_REPORTS);
    }

    /// One job.
    #[must_use]
    pub fn get(&self, id: &str) -> Option<&Job> {
        self.by_id.get(id)
    }

    /// The reports this process has produced, newest first.
    #[must_use]
    pub fn reports(&self) -> Vec<&Value> {
        self.reports.iter().collect()
    }

    /// One of those reports by its id.
    #[must_use]
    pub fn report(&self, id: &str) -> Option<&Value> {
        self.reports
            .iter()
            .find(|r| r.get("id").and_then(Value::as_str) == Some(id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_is_running_until_it_is_told_otherwise() {
        let mut jobs = Jobs::default();
        let id = jobs.start(Some("voron".into()), Some("cats.gcode".into()), 3);
        jobs.stage(&id, Stage::Asking { sample: 2, of: 3 });
        let seen = jobs.get(&id).unwrap().to_json();
        assert_eq!(seen["status"], "running");
        assert_eq!(seen["stage"]["stage"], "asking");
        assert_eq!(seen["stage"]["sample"], 2);
        assert_eq!(seen["samples"], 3);
        assert_eq!(seen["file"], "cats.gcode");
        assert!(seen.get("report").is_none());

        jobs.finish(&id, Outcome::Done(json!({"id": "diag-1", "diagnosis": {}})));
        let seen = jobs.get(&id).unwrap().to_json();
        assert_eq!(seen["status"], "done");
        assert_eq!(seen["report"]["id"], "diag-1");
        assert_eq!(jobs.report("diag-1").unwrap()["id"], "diag-1");
        assert!(jobs.report("diag-2").is_none());
    }

    #[test]
    fn a_failure_keeps_the_status_the_route_would_have_given() {
        let mut jobs = Jobs::default();
        let id = jobs.start(None, None, 1);
        jobs.finish(
            &id,
            Outcome::Failed {
                status: 502,
                error: "model failed (0 of 1 samples usable)".into(),
            },
        );
        let seen = jobs.get(&id).unwrap().to_json();
        assert_eq!(seen["status"], "failed");
        assert_eq!(seen["http_status"], 502);
        assert!(seen["error"].as_str().unwrap().contains("0 of 1"));
        assert!(jobs.reports().is_empty(), "a failure is not a report");
    }

    #[test]
    fn old_finished_jobs_make_room_and_running_ones_do_not() {
        let mut jobs = Jobs::default();
        let waiting = jobs.start(None, None, 1);
        let mut finished = Vec::new();
        for _ in 0..(KEEP + 10) {
            let id = jobs.start(None, None, 1);
            jobs.finish(&id, Outcome::Done(json!({"id": id})));
            finished.push(id);
        }
        assert!(jobs.get(&waiting).is_some(), "somebody is waiting for it");
        assert!(jobs.order.len() <= KEEP + 1);
        assert_eq!(jobs.reports().len(), KEEP_REPORTS);
        assert!(
            jobs.get(&finished[0]).is_none(),
            "the oldest finished run made room"
        );
        assert!(jobs.get(finished.last().unwrap()).is_some());
    }
}
