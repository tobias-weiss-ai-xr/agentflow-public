//! Triage of a failed attempt (spec: decisions/failed-attempts-are-triaged-
//! only-where-the-rules-cannot-decide, …triage-asks-two-bounded-questions,
//! …triage-actions-ride-existing-rails).
//!
//! Two questions, each at most five options (the decide-server contract):
//! `fault` — whose fault is this failure — and `next` — what to do about it.
//! Both carry the same bounded state (task, gate output tail, worker,
//! attempt history); neither carries the repository. The decision table
//! ([`decide`]) turns the `next` answer's band into an action on existing
//! rails; it never invents a new mechanism.

use super::{Band, Record};

/// `fault`: whose fault is the failure.
pub const FAULT_OPTIONS: [(&str, &str); 5] = [
    (
        "agent",
        "the worker's model lacked capability or made a mistake",
    ),
    (
        "task_spec",
        "the task description or acceptance command is ambiguous, contradictory or wrong",
    ),
    (
        "infra_config",
        "campaign configuration: credentials, endpoints, tooling, worker settings",
    ),
    (
        "gate_flaky",
        "the acceptance gate is flaky or environment-dependent",
    ),
    (
        "scope_conflict",
        "the task overlaps other tasks' scope or depends on unfinished work",
    ),
];

/// `next`: what the campaign should do now.
pub const NEXT_OPTIONS: [(&str, &str); 4] = [
    (
        "retry",
        "re-arm the task for another attempt on the same policy",
    ),
    (
        "escalate_cascade",
        "run the next agent attempt on the task's strongest cascade worker",
    ),
    (
        "give_up",
        "stop retrying this task now — it cannot succeed as specified",
    ),
    (
        "needs_revision",
        "the task text needs a revision before any further attempt",
    ),
];

const MAX_FIELD: usize = 600;
const MAX_TAIL: usize = 400;

/// The bounded state of a failed attempt. Everything is text the campaign
/// already has; nothing is read from the repository.
#[derive(Debug, Clone)]
pub struct Failure<'a> {
    pub id: &'a str,
    /// The task's instruction (its `title`).
    pub title: &'a str,
    /// Optional prose acceptance (`acceptance_prose`).
    pub prose: &'a str,
    pub accept: &'a str,
    pub cascade: Option<&'a [String]>,
    pub attempt: u32,
    pub max_attempts: u32,
    pub worker: &'a str,
    pub model: &'a str,
    pub error: &'a str,
    /// One line per prior attempt ("attempt 1 on w1: acceptance gate failed…").
    pub history: &'a str,
}

/// First `n` chars, on a line boundary when possible, with an ellipsis.
pub fn head(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n {
        return s.to_string();
    }
    let cut: String = s.chars().take(n).collect();
    match cut.rfind('\n').filter(|i| *i > n / 2) {
        Some(i) => format!("{}…", &cut[..i]),
        None => format!("{cut}…"),
    }
}

/// Last `n` chars (the gate's verdict is at the end of its output).
pub fn tail(s: &str, n: usize) -> String {
    let s = s.trim();
    if s.chars().count() <= n {
        return s.to_string();
    }
    let skip = s.chars().count() - n;
    let cut: String = s.chars().skip(skip).collect();
    let cut = cut.strip_prefix('\n').unwrap_or(&cut);
    match cut.find('\n').filter(|i| *i < 80) {
        Some(i) => cut[i + 1..].to_string(),
        None => format!("…{cut}"),
    }
}

fn state_block(f: &Failure) -> String {
    let mut s = format!(
        "Task `{id}` (attempt {attempt} of at most {max_attempts}): {title}\n\
Acceptance command: {accept}\n\
Failed on worker `{worker}` (model `{model}`).\nFailure: {error}",
        id = f.id,
        attempt = f.attempt,
        max_attempts = f.max_attempts,
        title = head(f.title, MAX_FIELD),
        accept = head(f.accept, 300),
        worker = f.worker,
        model = f.model,
        error = tail(f.error, MAX_TAIL),
    );
    if !f.prose.trim().is_empty() {
        s.push_str(&format!("\nProse acceptance: {}", head(f.prose, MAX_FIELD)));
    }
    if let Some(c) = f.cascade {
        s.push_str(&format!("\nCascade (cheapest first): {}", c.join(", ")));
    }
    if !f.history.trim().is_empty() {
        s.push_str(&format!("\nAttempt history:\n{}", head(f.history, 800)));
    }
    s
}

pub fn fault_question(f: &Failure) -> String {
    format!(
        "An agent campaign task failed its attempt. Judge whose fault the failure is.\n\n\
{}\n\nThe acceptance gate is the arbiter of quality; a transport or \
infrastructure outage would have been classified by the campaign's rules \
already and never reach you. Choose the one option that best explains the \
failure.",
        state_block(f)
    )
}

pub fn next_question(f: &Failure, fault: &str, fault_p: f64) -> String {
    format!(
        "An agent campaign task failed its attempt and will be re-armed unless \
you say otherwise. Judge what the campaign should do next.\n\n\
{}\n\nAssessment of the fault: `{fault}` (probability {fault_p:.2}).\n\n\
Each further attempt costs a full agent run; `retry` keeps today's policy; \
`escalate_cascade` needs a cascade and runs the next attempt on its \
strongest worker; `give_up` ends the task now; `needs_revision` asks the \
campaign director to revise the task first. Choose the one option that \
best applies.",
        state_block(f)
    )
}

/// What the campaign does with a triage answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    /// The journal's `action` label (`retry`, `escalate_cascade`, `give_up`,
    /// `needs_revision`, `escalate`, `defer`).
    pub action: &'static str,
    /// Whether the answer took effect as asked.
    pub applied: bool,
    pub note: String,
    /// Leaning text for a director consultation, when one is warranted.
    pub consult: Option<String>,
}

/// The decision table (spec: decisions/triage-actions-ride-existing-rails).
/// Pure: the caller applies `applied` effects and drains `consult`.
pub fn decide(next: &Record, has_cascade: bool, director: bool) -> Decision {
    let band = match next.band.as_str() {
        "apply" => Band::Apply,
        "escalate" => Band::Escalate,
        _ => Band::Defer,
    };
    let leaning = format!("{} ({:.2})", next.top, next.p);
    match band {
        Band::Apply => match next.top.as_str() {
            "give_up" => Decision {
                action: "give_up",
                applied: true,
                note: "task failed now; remaining attempts not run".into(),
                consult: None,
            },
            "escalate_cascade" if has_cascade => Decision {
                action: "escalate_cascade",
                applied: true,
                note: "next agent attempt on the strongest cascade worker".into(),
                consult: None,
            },
            "escalate_cascade" => Decision {
                action: "escalate_cascade",
                applied: false,
                note: "not applied: the task has no cascade — re-armed as retry".into(),
                consult: None,
            },
            "needs_revision" if director => Decision {
                action: "needs_revision",
                applied: true,
                note: "director asked to revise the task".into(),
                consult: Some(format!("triage: needs_revision ({:.2})", next.p)),
            },
            "needs_revision" => Decision {
                action: "needs_revision",
                applied: false,
                note: "not applied: no director declared — re-armed as retry".into(),
                consult: None,
            },
            _ => Decision {
                action: "retry",
                applied: true,
                note: "re-armed on the pre-existing policy".into(),
                consult: None,
            },
        },
        Band::Escalate if director => Decision {
            action: "escalate",
            applied: true,
            note: "leaning handed to the director".into(),
            consult: Some(format!("triage: leaning {leaning}")),
        },
        Band::Escalate => Decision {
            action: "escalate",
            applied: false,
            note: "not applied: no director declared — re-armed as retry".into(),
            consult: None,
        },
        Band::Defer => Decision {
            action: "defer",
            applied: false,
            note: match &next.error {
                Some(e) => format!("deferred: {e}"),
                None => format!("deferred: confidence {leaning} below the escalate band"),
            },
            consult: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static CASCADE: std::sync::LazyLock<Vec<String>> =
        std::sync::LazyLock::new(|| vec!["cheap".to_string(), "strong".to_string()]);

    fn failure<'a>() -> Failure<'a> {
        Failure {
            id: "t1",
            title: "Add the parser: write a JSON parser with tests.",
            prose: "The parser handles nested objects.",
            accept: "cargo test",
            cascade: Some(&CASCADE[..]),
            attempt: 2,
            max_attempts: 3,
            worker: "w1",
            model: "m1",
            error: "acceptance gate failed (exit 101): test parser::json failed\nassertion failed",
            history: "attempt 1 on w1: acceptance gate failed (exit 101)",
        }
    }

    fn rec(band: &str, top: &str, p: f64) -> Record {
        Record {
            ts: 0,
            seq: 2,
            point: "triage".into(),
            reason: None,
            task: Some("t1".into()),
            attempt: Some(2),
            question: "next".into(),
            options: NEXT_OPTIONS.iter().map(|(id, _)| id.to_string()).collect(),
            probabilities: Default::default(),
            raw_probabilities: Vec::new(),
            top: top.into(),
            p,
            band: band.into(),
            action: None,
            applied: false,
            note: None,
            calibrated: Some(true),
            temperature: None,
            wall_clock_s: 0.1,
            error: None,
        }
    }

    #[test]
    fn questions_are_bounded_and_carry_the_state() {
        assert!(
            FAULT_OPTIONS.len() <= 5 && NEXT_OPTIONS.len() <= 5,
            "decide-server contract"
        );
        let f = failure();
        let q = fault_question(&f);
        assert!(q.contains("Task `t1` (attempt 2 of at most 3): Add the parser"));
        assert!(q.contains("test parser::json failed"), "gate tail: {q}");
        assert!(q.contains("worker `w1` (model `m1`)"));
        assert!(q.contains("cheap, strong"));
        assert!(q.contains("attempt 1 on w1"));
        let n = next_question(&f, "task_spec", 0.93);
        assert!(n.contains("`task_spec` (probability 0.93)"));
        // Long fields are truncated, not dropped.
        let long = "x".repeat(5000);
        let mut f2 = failure();
        f2.title = &long;
        f2.error = &long;
        assert!(fault_question(&f2).len() < 2500);
        assert!(head(&long, 10).ends_with('…') && tail(&long, 10).starts_with('…'));
    }

    #[test]
    fn head_and_tail_cut_at_a_newline_when_one_lands_in_the_window() {
        // A newline inside the truncation window ends the cut at the line
        // boundary (… after the line) instead of mid-word.
        let with_nl = "line one\nline two\nline three";
        let h = head(with_nl, 20);
        assert!(h.starts_with("line one"), "{h}");
        assert!(h.ends_with('…'), "{h}");
        // tail() skips the leading newline and cuts at the first newline in
        // the window; a long single line gets the leading-ellipsis form.
        let t = tail("\nline A\nline B\n", 40);
        assert!(t.contains("line B"), "newline after trim: {t}");
        let t = tail(&"y".repeat(200), 10);
        assert!(t.starts_with('…'), "{t}");
    }

    // spec: decisions/triage-actions-ride-existing-rails — decision table
    #[test]
    fn decision_table_rides_existing_rails() {
        let yes = (true, true); // (has_cascade, director)
        let d = decide(&rec("apply", "retry", 0.95), yes.0, yes.1);
        assert!((d.action, d.applied) == ("retry", true) && d.consult.is_none());
        let d = decide(&rec("apply", "escalate_cascade", 0.95), true, true);
        assert!((d.action, d.applied) == ("escalate_cascade", true));
        let d = decide(&rec("apply", "escalate_cascade", 0.95), false, true);
        assert!(
            (d.action, d.applied) == ("escalate_cascade", false) && d.note.contains("no cascade")
        );
        let d = decide(&rec("apply", "give_up", 0.95), false, false);
        assert!((d.action, d.applied) == ("give_up", true) && d.consult.is_none());
        let d = decide(&rec("apply", "needs_revision", 0.95), false, true);
        assert!((d.action, d.applied) == ("needs_revision", true));
        assert!(d.consult.as_deref().unwrap().contains("needs_revision"));
        let d = decide(&rec("apply", "needs_revision", 0.95), false, false);
        assert!(
            (d.action, d.applied) == ("needs_revision", false) && d.note.contains("no director")
        );
        let d = decide(&rec("escalate", "give_up", 0.6), false, true);
        assert!((d.action, d.applied) == ("escalate", true) && d.consult.is_some());
        let d = decide(&rec("escalate", "give_up", 0.6), false, false);
        assert!((d.action, d.applied) == ("escalate", false));
        let mut low = rec("defer", "retry", 0.3);
        let d = decide(&low, true, true);
        assert!((d.action, d.applied) == ("defer", false) && d.consult.is_none());
        low.error = Some("decide worker timed out".into());
        assert!(decide(&low, true, true).note.contains("timed out"));
    }
}
