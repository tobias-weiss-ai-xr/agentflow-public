//! The decision journal (spec: decisions/decision-activity-is-journaled):
//! one append-only JSONL file, `<state dir>/decisions.jsonl`, one record per
//! question the decision layer asked — the question, the probability
//! distribution the decide worker answered, the band it fell in, and what
//! was done about it (or why nothing was). ADR-3: greppable, replayable,
//! never rewritten.

use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const FILE: &str = "decisions.jsonl";

/// One asked question and its consequence. `action`/`applied`/`note` are
/// filled by the caller once the effect is known; the record is written
/// exactly once, after that (`Decider::commit`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub ts: u64,
    /// Sequence number of the decide-worker invocation (1-based, per run).
    pub seq: u32,
    /// `triage` (a failed attempt) or `prescreen` (before a director consult).
    pub point: String,
    /// The director's decision point for a prescreen; the triage reason
    /// (`attempt_failed`) for a triage.
    pub reason: Option<String>,
    pub task: Option<String>,
    pub attempt: Option<u32>,
    /// `fault`, `next` or `intervene`.
    pub question: String,
    pub options: Vec<String>,
    /// Calibrated probability per option id, in option order.
    pub probabilities: std::collections::BTreeMap<String, f64>,
    /// The backend's unscaled distribution, when it reports one.
    pub raw_probabilities: Vec<f64>,
    pub top: String,
    pub p: f64,
    /// `apply`, `escalate` or `defer`.
    pub band: String,
    pub action: Option<String>,
    pub applied: bool,
    pub note: Option<String>,
    /// The backend's claim: did it apply a fitted temperature?
    pub calibrated: Option<bool>,
    pub temperature: Option<f64>,
    pub wall_clock_s: f64,
    pub error: Option<String>,
}

/// Append-only writer + tolerant reader for `decisions.jsonl`.
#[derive(Debug, Clone)]
pub struct Journal {
    path: PathBuf,
}

impl Journal {
    pub fn new(state_dir: &Path) -> Journal {
        Journal {
            path: state_dir.join(FILE),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append one record as a single JSON line, fsynced. Creates the state
    /// dir if needed. Never rewrites what is already there.
    pub fn append(&self, rec: &Record) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut line = serde_json::to_vec(rec).map_err(std::io::Error::other)?;
        line.push(b'\n');
        let mut f = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        f.write_all(&line)?;
        f.sync_all()
    }

    /// Every readable record, in order. Unparsable lines are skipped.
    pub fn read_all(&self) -> Vec<Record> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|l| serde_json::from_str::<Record>(l).ok())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(seq: u32) -> Record {
        Record {
            ts: 1,
            seq,
            point: "triage".into(),
            reason: None,
            task: Some("t1".into()),
            attempt: Some(1),
            question: "next".into(),
            options: vec!["retry".into(), "give_up".into()],
            probabilities: [("retry".to_string(), 0.2), ("give_up".to_string(), 0.8)]
                .into_iter()
                .collect(),
            raw_probabilities: vec![0.1, 0.9],
            top: "give_up".into(),
            p: 0.8,
            band: "escalate".into(),
            action: None,
            applied: false,
            note: None,
            calibrated: Some(true),
            temperature: Some(2.5),
            wall_clock_s: 0.12,
            error: None,
        }
    }

    #[test]
    fn journal_appends_one_json_line_per_record_and_reads_them_back() {
        let dir = std::env::temp_dir().join(format!("af-decisions-journal-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let j = Journal::new(&dir);
        assert!(j.read_all().is_empty(), "no file yet = no records");
        j.append(&rec(1)).unwrap();
        j.append(&rec(2)).unwrap();
        let text = std::fs::read_to_string(j.path()).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert!(text.contains("\"question\":\"next\""), "greppable: {text}");
        let all = j.read_all();
        assert_eq!(all.len(), 2);
        assert_eq!((all[0].seq, all[1].seq), (1, 2));
        assert_eq!(all[1].probabilities["give_up"], 0.8);
        // A truncated last line is skipped, never fatal.
        std::fs::write(j.path(), format!("{text}{{\"seq\":")).unwrap();
        assert_eq!(j.read_all().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
