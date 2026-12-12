//! The decision layer (ADR-18, change `2026-11-29-decision-layer`): a
//! calibrated decision model between the deterministic rules and the
//! generative director.
//!
//! The decide worker is an ordinary `workers.json` entry with a `command`
//! (ADR-1: a subprocess, never an HTTP client in af). For every question af
//! writes the request — `{"question": …, "options": [{"id","text"}…]}` — to
//! `<state>/prompts/decide-<n>.md`, runs the command with `{prompt}`
//! replaced by that path, and reads the decide-server contract back from
//! stdout: `{"option_ids": […], "probabilities": […], "raw_probabilities":
//! […], "calibrated": bool, "temperature": f}`.
//!
//! Two checkpoints use it (spec `decisions/spec.md`):
//!
//! - **triage** of a failed attempt the rules could not decide —
//!   [`triage`]: `fault` and `next`, banded act / escalate / defer;
//! - **pre-screen** in front of every director consultation —
//!   [`prescreen_question`]: it can only remove a consult, never add one.
//!
//! Every question is journaled to `decisions.jsonl` ([`journal`]) and
//! summarized by `af decisions` ([`report`]). Everything fails open: a
//! decide worker that cannot run, times out or answers garbage yields the
//! defer band and the pre-existing policy.

pub mod journal;
pub mod report;
pub mod triage;

pub use journal::{Journal, Record, FILE};
pub use report::report as report_text;

use crate::config::{Config, Settings, Worker};
use crate::state::{now_ts, Receipt, Store};
use serde_json::json;
use std::path::Path;

/// The synthetic receipt task id for decide-worker invocations: zero cost,
/// measured wall-clock, so the time spent deciding shows up in `af cost`.
pub const DECIDE_TASK_ID: &str = "__decide__";

/// What a top probability means for the campaign (the band policy:
/// act, escalate, or defer).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Band {
    /// At or above `apply_at`: act on the answer directly.
    Apply,
    /// `escalate_at`..`apply_at`: hand the leaning to the director.
    Escalate,
    /// Below `escalate_at` (or any error): the pre-existing policy.
    Defer,
}

impl Band {
    pub fn of(p: f64, apply_at: f64, escalate_at: f64) -> Band {
        if p >= apply_at {
            Band::Apply
        } else if p >= escalate_at {
            Band::Escalate
        } else {
            Band::Defer
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Band::Apply => "apply",
            Band::Escalate => "escalate",
            Band::Defer => "defer",
        }
    }
}

/// The decide worker, its band edges, and the journal. Owned by the run
/// loop; `None` wherever the campaign declares no `decisions` block.
pub struct Decider {
    worker: Worker,
    apply_at: f64,
    escalate_at: f64,
    timeout_s: u64,
    journal: Journal,
    seq: u32,
}

impl Decider {
    /// `Some` only when the campaign declares a `decisions` block (which
    /// `af validate` already proved names an enabled `command` worker).
    pub fn new(cfg: &Config, st: &Settings) -> Option<Decider> {
        let d = cfg.decisions.as_ref()?;
        let worker = cfg
            .workers
            .iter()
            .find(|w| w.name == d.worker && w.enabled)?
            .clone();
        Some(Decider {
            worker,
            apply_at: d.apply_at,
            escalate_at: d.escalate_at,
            timeout_s: d.timeout_s,
            journal: Journal::new(&st.state_dir),
            seq: 0,
        })
    }

    pub fn worker_name(&self) -> &str {
        &self.worker.name
    }

    pub fn journal_path(&self) -> &Path {
        self.journal.path()
    }

    /// Band of a top probability under this campaign's edges.
    pub fn band_of(&self, p: f64) -> Band {
        Band::of(p, self.apply_at, self.escalate_at)
    }

    /// Ask one question. Runs the decide worker ONCE (one forward pass on
    /// the backend), parses the decide-server contract, derives the band and
    /// returns the journal record with `action`/`applied`/`note` left for
    /// the caller. Any failure becomes `band = defer` plus `error`: the
    /// caller branches on the band only, so nothing can propagate.
    #[allow(clippy::too_many_arguments)]
    pub fn ask(
        &mut self,
        st: &Settings,
        store: &Store,
        point: &str,
        reason: &str,
        task: Option<(&str, u32)>,
        question_id: &str,
        question: &str,
        options: &[(&str, &str)],
        log: &dyn Fn(&str),
    ) -> Record {
        self.seq += 1;
        let seq = self.seq;
        let started = std::time::Instant::now();
        let options_json: Vec<serde_json::Value> = options
            .iter()
            .map(|(id, text)| json!({"id": id, "text": text}))
            .collect();
        let request = serde_json::to_string_pretty(&json!({
            "question": question,
            "options": options_json,
        }))
        .unwrap_or_default();
        // The block's timeout replaces the agent timeout; the stall watchdog
        // is off (a classifier prints once, at the end).
        let mut dst = st.clone();
        dst.agent_timeout_s = self.timeout_s;
        dst.agent_stall_s = 0;
        log(&format!(
            "decision: {point}/{question_id} → worker {}",
            self.worker.name
        ));
        let out = crate::execute::consult_cli(
            &dst,
            store,
            &self.worker,
            "decide",
            &request,
            seq,
            &st.state_dir,
            log,
        );
        let wall_clock_s = started.elapsed().as_secs_f64();
        let parsed = if out.passed() {
            parse_response(&out.stdout, options)
        } else {
            Err(format!(
                "decide worker exited {:?} (code {}){}",
                out.kind,
                out.code
                    .map(|c| c.to_string())
                    .unwrap_or_else(|| "-".into()),
                crate::execute::last_output_line(&out)
                    .map(|l| format!("; last output: {l}"))
                    .unwrap_or_default()
            ))
        };
        let ids: Vec<String> = options.iter().map(|(id, _)| id.to_string()).collect();
        let mut rec = Record {
            ts: now_ts(),
            seq,
            point: point.to_string(),
            reason: Some(reason.to_string()),
            task: task.map(|(t, _)| t.to_string()),
            attempt: task.map(|(_, a)| a),
            question: question_id.to_string(),
            options: ids.clone(),
            probabilities: Default::default(),
            raw_probabilities: Vec::new(),
            top: String::new(),
            p: 0.0,
            band: Band::Defer.name().to_string(),
            action: None,
            applied: false,
            note: None,
            calibrated: None,
            temperature: None,
            wall_clock_s,
            error: None,
        };
        let outcome = match parsed {
            Ok(p) => {
                rec.probabilities = ids
                    .iter()
                    .cloned()
                    .zip(p.probabilities.iter().copied())
                    .collect();
                rec.raw_probabilities = p.raw_probabilities;
                rec.calibrated = Some(p.calibrated);
                rec.temperature = p.temperature;
                let (top, best) = ids
                    .iter()
                    .zip(p.probabilities.iter())
                    .max_by(|a, b| a.1.total_cmp(b.1))
                    .map(|(id, p)| (id.clone(), *p))
                    .unwrap_or_default();
                rec.top = top;
                rec.p = best;
                rec.band = self.band_of(best).name().to_string();
                "decided"
            }
            Err(e) => {
                rec.band = Band::Defer.name().to_string();
                rec.error = Some(e);
                "error"
            }
        };
        // Ledger: zero cost, real wall-clock (spec: decisions/decision-
        // activity-is-journaled).
        let _ = store.append_receipt(&Receipt {
            task: DECIDE_TASK_ID.to_string(),
            attempt: seq,
            worker: self.worker.name.clone(),
            model: if self.worker.model.is_empty() {
                "decide-server".to_string()
            } else {
                self.worker.model.clone()
            },
            wall_clock_s,
            tokens: None,
            turns: None,
            prompt_tokens: None,
            completion_tokens: None,
            ts: rec.ts,
            outcome: outcome.to_string(),
            error: rec.error.clone(),
            // Convention of the ledger: no provider cost reported → `None`
            // (never a "measured free run"); tokens are `None` too, so no
            // estimate is inferred.
            cost_micros: None,
            contracts: None,
            failure_class: None,
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
        });
        if outcome == "error" {
            log(&format!(
                "decision: {question_id}: {} (deferring)",
                rec.error.as_deref().unwrap_or("?")
            ));
        }
        rec
    }

    /// Write the record once the caller knows the effect.
    pub fn commit(&self, rec: &Record) {
        let _ = self.journal.append(rec);
    }
}

/// A parsed decide-server response.
#[derive(Debug, Clone, PartialEq)]
pub struct Parsed {
    pub probabilities: Vec<f64>,
    pub raw_probabilities: Vec<f64>,
    pub calibrated: bool,
    pub temperature: Option<f64>,
}

/// The decide-server contract: a JSON object with `probabilities` (one
/// number per option, in option order), optional `option_ids` (must match
/// the asked ids when present), optional `raw_probabilities`, `calibrated`
/// and `temperature`. The last JSON object on stdout wins, so a shim may
/// log before it. Anything else is an error (→ defer).
pub fn parse_response(stdout: &str, options: &[(&str, &str)]) -> Result<Parsed, String> {
    let ids: Vec<&str> = options.iter().map(|(id, _)| *id).collect();
    // The whole output first (a pretty-printed response), else the last JSON
    // object line by line (a shim may log before the answer).
    let whole = serde_json::from_str::<serde_json::Value>(stdout.trim())
        .ok()
        .filter(|v| v.is_object());
    let obj = whole.or_else(|| {
        stdout
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .rev()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v.is_object())
    });
    let v = obj.ok_or_else(|| format!("no JSON object in decide worker output: {stdout:?}"))?;
    if let Some(serde_json::Value::Array(answered)) = v.get("option_ids") {
        let answered: Vec<&str> = answered.iter().filter_map(|x| x.as_str()).collect();
        if answered != ids {
            return Err(format!(
                "decide worker answered options {answered:?}, not {ids:?}"
            ));
        }
    }
    let probs = v
        .get("probabilities")
        .and_then(|p| p.as_array())
        .ok_or("response without a `probabilities` array")?;
    let probabilities: Vec<f64> = probs
        .iter()
        .map(|p| p.as_f64().ok_or("a probability that is not a number"))
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())?;
    if probabilities.len() != ids.len() {
        return Err(format!(
            "{} probabilities for {} options",
            probabilities.len(),
            ids.len()
        ));
    }
    if probabilities
        .iter()
        .any(|p| !p.is_finite() || *p < 0.0 || *p > 1.0)
    {
        return Err(format!("probabilities outside [0, 1]: {probabilities:?}"));
    }
    let raw_probabilities = v
        .get("raw_probabilities")
        .and_then(|p| p.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_f64()).collect())
        .unwrap_or_else(|| probabilities.clone());
    let calibrated = v
        .get("calibrated")
        .and_then(|c| c.as_bool())
        .unwrap_or(false);
    let temperature = v.get("temperature").and_then(|t| t.as_f64());
    Ok(Parsed {
        probabilities,
        raw_probabilities,
        calibrated,
        temperature,
    })
}

/// The pre-screen's one question: should the director be consulted at this
/// decision point? `proceed`, `declare_done` and `give_up` all mean "no
/// consult" — the run takes exactly the director-creates-no-work path
/// (only the done gate still decides success).
pub const PRESCREEN_OPTIONS: [(&str, &str); 4] = [
    ("proceed", "let the run continue on its own policy"),
    ("intervene", "consult the director now"),
    (
        "declare_done",
        "the work is complete; only the done gate should decide",
    ),
    (
        "give_up",
        "take the run's exit path without further intervention",
    ),
];

/// The pre-screen question (spec: decisions/director-consults-are-pre-
/// screened): the decision point, its explanation and a compact board.
pub fn prescreen_question(reason: &str, explanation: &str, board: &str) -> String {
    format!(
        "You screen whether a campaign director should be consulted.\n\n\
Decision point: {reason}\nTrigger: {explanation}\n\nCampaign state:\n{board}\n\n\
Should the director intervene now, or should the run proceed on its own? \
Answer with the option that best applies. `declare_done` means the work is \
complete and only the done gate should decide; `give_up` means the run \
should take its exit path without further intervention."
    )
}

/// One line per task state plus the budget, for the pre-screen question.
pub fn board_summary(
    status: &std::collections::HashMap<String, crate::state::TaskStatus>,
    budget: &str,
) -> String {
    use crate::config::TaskState;
    let mut counts: std::collections::BTreeMap<&str, usize> = Default::default();
    for s in status.values() {
        let name = match s.state {
            TaskState::Done => "done",
            TaskState::Ready => "ready",
            TaskState::Running => "running",
            TaskState::Failed => "failed",
        };
        *counts.entry(name).or_default() += 1;
    }
    let mut lines: Vec<String> = counts.iter().map(|(k, n)| format!("{k}: {n}")).collect();
    if lines.is_empty() {
        lines.push("no tasks".into());
    }
    lines.push(budget.to_string());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPTS: [(&str, &str); 4] = [
        ("retry", "run the attempt again"),
        ("escalate_cascade", "stronger worker"),
        ("give_up", "stop retrying"),
        ("needs_revision", "the task text is wrong"),
    ];

    // spec: decisions/triage-asks-two-bounded-questions#confidence-bands-follow-the-configured-edges
    #[test]
    fn confidence_bands_follow_the_configured_edges() {
        assert_eq!(Band::of(0.95, 0.9, 0.45), Band::Apply);
        assert_eq!(
            Band::of(0.9, 0.9, 0.45),
            Band::Apply,
            "apply_at is inclusive"
        );
        assert_eq!(Band::of(0.6, 0.9, 0.45), Band::Escalate);
        assert_eq!(
            Band::of(0.45, 0.9, 0.45),
            Band::Escalate,
            "escalate_at is inclusive"
        );
        assert_eq!(Band::of(0.3, 0.9, 0.45), Band::Defer);
        assert_eq!(Band::of(f64::NAN, 0.9, 0.45), Band::Defer);
    }

    #[test]
    fn parses_the_decide_server_contract() {
        let p = parse_response(
            r#"{"choice":2,"option_ids":["retry","escalate_cascade","give_up","needs_revision"],
                "probabilities":[0.1,0.05,0.8,0.05],"raw_probabilities":[0.01,0.01,0.97,0.01],
                "temperature":2.44,"calibrated":true}"#,
            &OPTS,
        )
        .unwrap();
        assert_eq!(p.probabilities, vec![0.1, 0.05, 0.8, 0.05]);
        assert_eq!(p.raw_probabilities[2], 0.97);
        assert!(p.calibrated && p.temperature == Some(2.44));
        // Without `option_ids` the probabilities map by position; without
        // `raw_probabilities` they double as the raw ones; `calibrated`
        // defaults to false (uncalibrated is the safe assumption).
        let p = parse_response(
            "{ \"log\": \"x\" }\n{\"probabilities\":[0.7,0.1,0.1,0.1]}",
            &OPTS,
        )
        .unwrap();
        assert_eq!(p.probabilities[0], 0.7);
        assert_eq!(p.raw_probabilities, p.probabilities);
        assert!(!p.calibrated);
    }

    // spec: decisions/triage-asks-two-bounded-questions#response-without-a-distribution-is-an-error
    #[test]
    fn response_without_a_distribution_is_an_error() {
        assert!(parse_response(r#"{"choice":2}"#, &OPTS).is_err());
        assert!(
            parse_response(r#"{"probabilities":[0.5,0.5]}"#, &OPTS).is_err(),
            "wrong arity"
        );
        assert!(
            parse_response(r#"{"option_ids":["retry"],"probabilities":[1.0]}"#, &OPTS).is_err()
        );
        assert!(parse_response("not json", &OPTS).is_err());
        assert!(
            parse_response(r#"{"probabilities":[1.5,0,0,0]}"#, &OPTS).is_err(),
            "out of range"
        );
        assert!(parse_response("", &OPTS).is_err());
    }

    #[test]
    fn prescreen_question_carries_point_trigger_and_board() {
        let q = prescreen_question(
            "check",
            "periodic check after 3 rounds",
            "done: 1\nready: 2",
        );
        assert!(q.contains("Decision point: check"));
        assert!(q.contains("periodic check after 3 rounds"));
        assert!(q.contains("done: 1\nready: 2"));
    }
}
