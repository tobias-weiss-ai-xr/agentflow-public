//! One acceptance-gate verdict per (task, commit) per run.
//!
//! The gate is the most expensive thing `af` does that is not an agent: a
//! `rust` gate is 12–20 minutes on the build host. Two paths can ask it the
//! same question about the same commit in one run — a pre-dispatch
//! re-validation of an archived branch, and the gate-only retry that attaches
//! to that same commit afterwards — and the second question contains no new
//! information.
//!
//! This module is deliberately NARROW about what it remembers, because a
//! wider contract is wrong:
//!
//! * the pre-dispatch re-validation RECORDS its answer and never reads one.
//!   It is the judgment being sought, and answering it from memory would
//!   freeze a flaky gate's first answer for the whole run — a gate that fails
//!   once and passes on a retry is a real, observed pattern (see
//!   `gate_flake_retry_does_not_rerun_the_agent`).
//! * the ATTEMPT path CONSULTS before it gates. That is the duplicate: the
//!   reuse path already judged this exact commit minutes ago.
//!
//! It is also deliberately NOT durable. A gate host that was out of disk may
//! be fixed between runs, so a remembered failure must not survive the
//! process that observed it; and the key carries the task id, so a verdict
//! can never leak across tasks.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// What the gate answered about one commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verdict {
    /// The gate's exit status; `None` when it never produced one (the accept
    /// timeout killed it).
    pub exit: Option<i32>,
    /// The bounded tail of the gate's combined output — the same text a fresh
    /// run would put in the receipt, so a remembered failure is
    /// byte-identical to a fresh one.
    pub tail: String,
}

impl Verdict {
    /// `true` when the gate accepted the commit.
    pub fn passed(&self) -> bool {
        self.exit == Some(0)
    }
}

/// The shared handle [`ExecCtx`](crate::execute::ExecCtx) carries, exactly
/// like [`crate::worktree::MergeLocks`].
pub type GateVerdictsRef = Arc<GateVerdicts>;

/// The run's gate-verdict memory.
#[derive(Debug, Default)]
pub struct GateVerdicts(Mutex<HashMap<(String, String), Verdict>>);

impl GateVerdicts {
    pub fn new() -> GateVerdictsRef {
        Arc::new(GateVerdicts::default())
    }

    /// Record what the gate answered about `task`'s commit `sha`.
    pub fn record(&self, task: &str, sha: &str, verdict: Verdict) {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert((task.to_string(), sha.to_string()), verdict);
    }

    /// The remembered verdict for `task`'s commit `sha`, if this run already
    /// asked about it.
    pub fn get(&self, task: &str, sha: &str) -> Option<Verdict> {
        self.0
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&(task.to_string(), sha.to_string()))
            .cloned()
    }

    /// How many verdicts are remembered.
    pub fn len(&self) -> usize {
        self.0.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// The bounded tail of a gate's combined output — the same cut
/// `execute::gate_error_tail` applies, so a remembered failure reads exactly
/// like a fresh one.
pub fn bounded_tail(out: &crate::subprocess::CmdOut) -> String {
    let combined = out.combined();
    const MAX: usize = 200;
    if combined.len() <= MAX {
        return combined.trim().to_string();
    }
    let tail = &combined[combined.len() - MAX..];
    // Cut on a line boundary so the remembered tail never starts mid-word.
    match tail.find('\n') {
        Some(i) => tail[i + 1..].trim().to_string(),
        None => tail.trim().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: lifecycle/a-gate-verdict-is-remembered-per-commit-for-the-run#verdicts-do-not-outlive-the-run
    #[test]
    fn a_verdict_is_remembered_per_task_and_commit() {
        let v = GateVerdicts::new();
        assert!(v.is_empty());
        v.record(
            "A",
            "abc",
            Verdict {
                exit: Some(1),
                tail: "test failed".into(),
            },
        );
        assert_eq!(v.len(), 1);
        let got = v.get("A", "abc").expect("remembered");
        assert_eq!(got.exit, Some(1));
        assert_eq!(got.tail, "test failed");
        assert!(!got.passed());
    }

    // spec: lifecycle/a-gate-verdict-is-remembered-per-commit-for-the-run
    // spec: lifecycle/a-gate-verdict-is-remembered-per-commit-for-the-run#a-commit-is-gated-once-per-run
    #[test]
    fn the_second_question_about_a_commit_is_answered_from_memory() {
        // The contract the attempt path relies on: the reuse path judged this
        // commit, and the attempt that attaches to it is answered from that
        // answer instead of running the gate a second time.
        let v = GateVerdicts::new();
        assert!(v.get("A", "S").is_none(), "nothing remembered yet");
        v.record(
            "A",
            "S",
            Verdict {
                exit: Some(1),
                tail: "test failed".into(),
            },
        );
        let hit = v.get("A", "S").expect("remembered");
        assert_eq!(hit.exit, Some(1));
        assert_eq!(hit.tail, "test failed", "the SAME tail a fresh run writes");
    }

    // spec: lifecycle/a-gate-verdict-is-remembered-per-commit-for-the-run#a-different-commit-is-gated-anew
    #[test]
    fn a_different_commit_or_task_is_asked_anew() {
        let v = GateVerdicts::new();
        v.record(
            "A",
            "abc",
            Verdict {
                exit: Some(1),
                tail: "x".into(),
            },
        );
        assert!(v.get("A", "def").is_none(), "a different commit is new");
        assert!(v.get("B", "abc").is_none(), "another task is new");
    }

    #[test]
    fn a_passing_verdict_is_recognised() {
        let v = GateVerdicts::new();
        v.record(
            "A",
            "abc",
            Verdict {
                exit: Some(0),
                tail: String::new(),
            },
        );
        assert!(v.get("A", "abc").unwrap().passed());
    }

    #[test]
    fn a_killed_gate_remembers_no_exit_status() {
        let v = GateVerdicts::new();
        v.record(
            "A",
            "abc",
            Verdict {
                exit: None,
                tail: "(accept timeout)".into(),
            },
        );
        let got = v.get("A", "abc").unwrap();
        assert!(!got.passed(), "no exit status is never a pass");
    }

    #[test]
    fn a_long_output_is_cut_on_a_line_boundary_and_stays_bounded() {
        // Plenty of newlines inside the last 200 chars, so the cut lands on one
        // and the remembered tail never starts mid-word.
        let out = crate::subprocess::CmdOut {
            kind: crate::subprocess::CmdKind::NonZero,
            code: Some(1),
            stdout: format!("{}\n{}", "a".repeat(400), "the last line"),
            stderr: String::new(),
        };
        let tail = bounded_tail(&out);
        assert_eq!(tail, "the last line", "the cut lands on a line boundary");

        // A single over-long line with no boundary: it is truncated from the
        // front rather than dropped, and stays bounded.
        let one_line = crate::subprocess::CmdOut {
            kind: crate::subprocess::CmdKind::NonZero,
            code: Some(1),
            stdout: "z".repeat(500),
            stderr: String::new(),
        };
        let tail = bounded_tail(&one_line);
        assert_eq!(tail.len(), 200, "bounded: {}", tail.len());
        assert!(tail.chars().all(|c| c == 'z'), "kept from the front");
    }

    #[test]
    fn a_short_output_is_kept_whole() {
        let out = crate::subprocess::CmdOut {
            kind: crate::subprocess::CmdKind::NonZero,
            code: Some(1),
            stdout: "  error: nope\n".into(),
            stderr: String::new(),
        };
        assert_eq!(bounded_tail(&out), "error: nope");
    }
}
