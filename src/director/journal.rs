//! The director journal (spec: director/director-activity-is-journaled):
//! one append-only JSONL record per consultation at
//! `<state dir>/director.jsonl`. Never rewritten; a truncated last line
//! (killed process) is skipped on read, never fatal.

use super::actions::{task_facts, TaskFact, Verdict};
use crate::config::Config;
use crate::state::{now_ts, TaskStatus};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};

pub const FILE: &str = "director.jsonl";

/// One consultation, as appended to the journal.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub ts: u64,
    pub round: u32,
    /// `deadlock`, `retries_exhausted`, `goal_unmet`, `budget`, `check`,
    /// or the skip reason (`unparseable` is a response-level fact and lives
    /// in `raw_response`/`actions`).
    pub reason: String,
    pub explanation: String,
    /// The request's task summary (spec: director-activity-is-journaled).
    pub tasks: BTreeMap<String, TaskFact>,
    pub worker: String,
    /// The raw response text; `None` when the director was NOT consulted
    /// (`skipped` is then set).
    #[serde(default)]
    pub raw_response: Option<String>,
    /// Why no consultation happened (`--no-director`, `rounds_exhausted`,
    /// `cost_budget`) — the loop proceeded as if the director had answered
    /// `give_up`.
    #[serde(default)]
    pub skipped: Option<String>,
    /// `ok`, `unparseable` (not a JSON array of actions: nothing applied,
    /// never fatal — spec: director-responses-are-typed-actions) or
    /// `error` (transport).
    #[serde(default)]
    pub response_status: String,
    /// Each action with `applied`/`ignored` and its reason.
    pub actions: Vec<Verdict>,
    #[serde(default)]
    pub tokens: Option<u64>,
    #[serde(default)]
    pub cost_micros: Option<u64>,
    #[serde(default)]
    pub wall_clock_s: f64,
    /// Transport error (`harness: …`, `agent exited …`), if any.
    #[serde(default)]
    pub error: Option<String>,
}

impl Record {
    /// A record for a decision point at which the director was not consulted.
    pub fn skipped(
        round: u32,
        reason: &str,
        explanation: String,
        tasks: BTreeMap<String, TaskFact>,
    ) -> Record {
        Record {
            ts: now_ts(),
            round,
            reason: reason.to_string(),
            explanation,
            tasks,
            worker: String::new(),
            raw_response: None,
            skipped: Some(reason.to_string()),
            response_status: "skipped".to_string(),
            actions: Vec::new(),
            tokens: None,
            cost_micros: None,
            wall_clock_s: 0.0,
            error: None,
        }
    }

    pub fn facts(cfg: &Config, status: &HashMap<String, TaskStatus>) -> BTreeMap<String, TaskFact> {
        task_facts(cfg, status)
    }

    /// Applied `add_task`/`spawn_subtask` verdicts in this record.
    pub fn tasks_added(&self) -> u32 {
        self.actions
            .iter()
            .filter(|v| v.applied && matches!(v.kind.as_str(), "add_task" | "spawn_subtask"))
            .count() as u32
    }

    pub fn applied(&self) -> impl Iterator<Item = &Verdict> {
        self.actions.iter().filter(|v| v.applied)
    }
}

/// Aggregates `af status` prints (spec: director-activity-is-journaled).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Summary {
    /// Consultations that reached the director.
    pub rounds_used: u32,
    pub tasks_added: u32,
    pub last_reason: Option<String>,
    pub last_skipped: Option<String>,
    pub spent_usd: f64,
}

/// Append-only writer + tolerant reader for `director.jsonl`.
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

    /// Every readable record, in order. Unparsable lines (a truncated last
    /// line, a stray edit) are skipped, never fatal.
    pub fn read_all(&self) -> Vec<Record> {
        let Ok(text) = std::fs::read_to_string(&self.path) else {
            return Vec::new();
        };
        text.lines()
            .filter_map(|l| serde_json::from_str::<Record>(l).ok())
            .collect()
    }

    /// Aggregates over the journal: rounds that reached the director, tasks
    /// the director added, the last reason and skip.
    pub fn summary(&self) -> Summary {
        let mut s = Summary::default();
        for r in self.read_all() {
            if r.skipped.is_none() {
                s.rounds_used += 1;
            }
            s.tasks_added += r.tasks_added();
            s.spent_usd += r.cost_micros.map_or(0.0, |m| m as f64 / 1_000_000.0);
            s.last_reason = Some(r.reason.clone());
            s.last_skipped = r.skipped.clone();
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "af-director-journal-{label}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    fn verdict(kind: &str, applied: bool, reason: Option<&str>) -> Verdict {
        Verdict {
            kind: kind.into(),
            applied,
            reason: reason.map(str::to_string),
            summary: String::new(),
            state: None,
        }
    }

    // spec: director/director-activity-is-journaled#journal-records-ignored-actions
    #[test]
    fn journal_round_trips_and_records_ignored_actions() {
        let dir = tmp("rt");
        let j = Journal::new(&dir);
        assert!(j.read_all().is_empty(), "no file yet ⇒ empty, not an error");
        let mut tasks = BTreeMap::new();
        tasks.insert(
            "t1".into(),
            TaskFact {
                id: "t1".into(),
                title: "one".into(),
                status: "ready".into(),
                attempts: 0,
                last_error: None,
            },
        );
        let rec = Record {
            ts: 1_795_737_600,
            round: 1,
            reason: "goal_unmet".into(),
            explanation: "done gate failed: README.md missing".into(),
            tasks: tasks.clone(),
            worker: "boss".into(),
            raw_response: Some(r#"[{"kind":"add_task","id":"t9","title":"nine","scope":["src/"],"accept":"true"},{"kind":"add_task","id":"t10","title":"ten","scope":["src/"],"accept":"true"}]"#.into()),
            skipped: None,
            response_status: "ok".to_string(),
            actions: vec![
                verdict("add_task", true, None),
                verdict("add_task", false, Some("new_task_budget")),
            ],
            tokens: Some(321),
            cost_micros: Some(1_500),
            wall_clock_s: 1.25,
            error: None,
        };
        j.append(&rec).unwrap();
        let rec2 = Record::skipped(
            2,
            "rounds_exhausted",
            "second decision point".into(),
            tasks.clone(),
        );
        j.append(&rec2).unwrap();

        let all = j.read_all();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0], rec, "record round-trips byte-for-byte in meaning");
        // The ignored action carries `applied: false` and its reason verbatim.
        let ignored = &all[0].actions[1];
        assert!(!ignored.applied && ignored.reason.as_deref() == Some("new_task_budget"));
        assert_eq!(all[0].tasks_added(), 1);
        assert_eq!(all[1].skipped.as_deref(), Some("rounds_exhausted"));
        assert_eq!(all[1].round, 2);

        let s = j.summary();
        assert_eq!(s.rounds_used, 1, "a skipped decision point is not a round");
        assert_eq!(s.tasks_added, 1);
        assert_eq!(s.last_reason.as_deref(), Some("rounds_exhausted"));
        assert!((s.spent_usd - 0.0015).abs() < 1e-9);
        assert_eq!(all[0].response_status, "ok");
        assert_eq!(all[1].response_status, "skipped");

        // Append-only: the file is never rewritten, only grown.
        let before = std::fs::read_to_string(j.path()).unwrap();
        j.append(&rec).unwrap();
        let after = std::fs::read_to_string(j.path()).unwrap();
        assert!(after.starts_with(&before) && after.len() > before.len());
        assert_eq!(j.path(), dir.join(FILE));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_last_line_is_skipped_not_fatal() {
        let dir = tmp("trunc");
        std::fs::create_dir_all(&dir).unwrap();
        let j = Journal::new(&dir);
        let rec = Record::skipped(1, "cost_budget", "x".into(), BTreeMap::new());
        j.append(&rec).unwrap();
        // Simulate a kill mid-write: a partial last line.
        let mut text = std::fs::read_to_string(j.path()).unwrap();
        text.push_str("{\"ts\":1,\"round\":2,\"reason\":\"goal_un");
        std::fs::write(j.path(), text).unwrap();
        let all = j.read_all();
        assert_eq!(all.len(), 1, "the complete record survives");
        assert_eq!(all[0].reason, "cost_budget");
        // Garbage-only file ⇒ empty.
        std::fs::write(j.path(), "not json\n").unwrap();
        assert!(j.read_all().is_empty());
        assert!(j.summary().last_reason.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
