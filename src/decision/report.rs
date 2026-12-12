//! `af decisions` (spec: cli/decision-report): the decision journal as a
//! report — per checkpoint and question, how many answers fell in each
//! band, what the top answers were, how confident the decide worker was,
//! and, where a ground truth exists, whether it was right.

use super::{journal::Journal, Band, Record, FILE};
use crate::state::{Receipt, Store};
use std::collections::BTreeMap;
use std::path::Path;

#[derive(Default)]
struct Group {
    n: usize,
    bands: BTreeMap<String, usize>,
    tops: BTreeMap<String, usize>,
    actions: BTreeMap<String, usize>,
    p_sum: f64,
    /// (passed, total) of the next attempts after an applied retry/escalate.
    realized: (usize, usize),
    /// consults removed by the pre-screen, of the pre-screen answers.
    removed: usize,
}

/// Render the report for a state dir. Pure formatting over the journal and
/// the receipts; no configuration needed.
pub fn report(state_dir: &Path) -> String {
    let records = Journal::new(state_dir).read_all();
    if records.is_empty() {
        return format!("decisions: no decisions recorded ({FILE} absent or empty)");
    }
    let receipts = Store::new(state_dir.to_path_buf()).load_receipts();
    render(&records, &receipts)
}

fn passed(r: &Receipt) -> bool {
    matches!(r.outcome.as_str(), "merged" | "verified")
}

/// The first receipt of the task after the triage's attempt: did the next
/// attempt pass its gate?
fn next_attempt_passed(rec: &Record, receipts: &[Receipt]) -> Option<bool> {
    let task = rec.task.as_deref()?;
    let attempt = rec.attempt?;
    receipts
        .iter()
        .filter(|r| r.task == task && r.attempt > attempt)
        .min_by_key(|r| r.attempt)
        .map(passed)
}

fn render(records: &[Record], receipts: &[Receipt]) -> String {
    let mut groups: BTreeMap<(String, String), Group> = BTreeMap::new();
    let mut uncalibrated = 0usize;
    let mut points = std::collections::BTreeSet::new();
    let mut errors = 0usize;
    for r in records {
        points.insert(r.point.clone());
        errors += r.error.is_some() as usize;
        uncalibrated += (r.calibrated == Some(false)) as usize;
        let g = groups
            .entry((r.point.clone(), r.question.clone()))
            .or_default();
        g.n += 1;
        g.p_sum += r.p;
        *g.bands.entry(r.band.clone()).or_default() += 1;
        if r.error.is_none() {
            *g.tops.entry(r.top.clone()).or_default() += 1;
        }
        if let Some(a) = &r.action {
            *g.actions.entry(a.clone()).or_default() += 1;
        }
        if r.point == "triage"
            && r.question == "next"
            && r.applied
            && matches!(
                r.action.as_deref(),
                Some("retry") | Some("escalate_cascade")
            )
        {
            g.realized.1 += 1;
            if next_attempt_passed(r, receipts) == Some(true) {
                g.realized.0 += 1;
            }
        }
        if r.point == "prescreen" && r.applied && r.action.as_deref() == Some("skip_consult") {
            g.removed += 1;
        }
    }
    let mut out = String::new();
    out.push_str(&format!(
        "decisions: {} question(s) across {} checkpoint(s){}\n",
        records.len(),
        points.len(),
        if errors > 0 {
            format!(", {errors} error(s)")
        } else {
            String::new()
        }
    ));
    if uncalibrated > 0 {
        out.push_str(&format!(
            "⚠ uncalibrated decide worker ({uncalibrated} answer(s) carry calibrated=false): probabilities are not calibrated — band edges may be off\n"
        ));
    }
    for ((point, question), g) in &groups {
        let mean_p = if g.n > 0 { g.p_sum / g.n as f64 } else { 0.0 };
        out.push_str(&format!(
            "{point}/{question}  n={}  apply {} · escalate {} · defer {}  mean top-p {:.2}\n",
            g.n,
            g.bands.get(Band::Apply.name()).copied().unwrap_or(0),
            g.bands.get(Band::Escalate.name()).copied().unwrap_or(0),
            g.bands.get(Band::Defer.name()).copied().unwrap_or(0),
            mean_p
        ));
        out.push_str(&format!("  top answers: {}\n", counts(&g.tops)));
        if !g.actions.is_empty() {
            out.push_str(&format!("  actions: {}\n", counts(&g.actions)));
        }
        if g.realized.1 > 0 {
            out.push_str(&format!(
                "  realized: next attempt passed {}/{} after an applied retry/escalate\n",
                g.realized.0, g.realized.1
            ));
        }
        if g.removed > 0 {
            out.push_str(&format!(
                "  pre-screen removed {}/{} consult(s)\n",
                g.removed, g.n
            ));
        }
    }
    out
}

fn counts(m: &BTreeMap<String, usize>) -> String {
    if m.is_empty() {
        return "—".to_string();
    }
    let mut items: Vec<(&String, &usize)> = m.iter().collect();
    items.sort_by(|a, b| b.1.cmp(a.1).then_with(|| a.0.cmp(b.0)));
    items
        .iter()
        .map(|(k, v)| format!("{k} {v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[allow(clippy::too_many_arguments)] // journal-record fixture fields
    fn rec(
        point: &str,
        question: &str,
        top: &str,
        p: f64,
        band: &str,
        action: Option<&str>,
        applied: bool,
        calibrated: bool,
        attempt: u32,
    ) -> Record {
        Record {
            ts: 1,
            seq: 1,
            point: point.into(),
            reason: None,
            task: Some("t1".into()),
            attempt: Some(attempt),
            question: question.into(),
            options: vec![top.into()],
            probabilities: [(top.to_string(), p)].into_iter().collect(),
            raw_probabilities: vec![p],
            top: top.into(),
            p,
            band: band.into(),
            action: action.map(str::to_string),
            applied,
            note: None,
            calibrated: Some(calibrated),
            temperature: None,
            wall_clock_s: 0.1,
            error: None,
        }
    }

    fn receipt(task: &str, attempt: u32, outcome: &str) -> Receipt {
        Receipt {
            task: task.into(),
            attempt,
            worker: "w1".into(),
            model: "m".into(),
            wall_clock_s: 1.0,
            tokens: None,
            turns: None,
            prompt_tokens: None,
            completion_tokens: None,
            ts: 2,
            outcome: outcome.into(),
            error: None,
            cost_micros: None,
            contracts: None,
            failure_class: None,
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
        }
    }

    // spec: cli/decision-report#report-with-no-decisions
    #[test]
    fn report_with_no_decisions() {
        let dir = std::env::temp_dir().join(format!("af-decisions-empty-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let out = report(&dir);
        assert!(out.contains("no decisions recorded"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: cli/decision-report#report-loads-the-journal-and-receipts-from-disk
    #[test]
    fn report_reads_journal_and_receipts_from_disk() {
        let dir = std::env::temp_dir().join(format!("af-decisions-disk-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let journal = Journal::new(&dir);
        journal
            .append(&rec(
                "triage",
                "next",
                "retry",
                0.9,
                "apply",
                Some("retry"),
                true,
                true,
                1,
            ))
            .unwrap();
        let store = Store::new(dir.clone());
        store
            .append_receipt(&receipt("t1", 1, "failed"))
            .and_then(|_| store.append_receipt(&receipt("t1", 2, "merged")))
            .unwrap();
        let out = report(&dir);
        assert!(out.contains("decisions: 1 question"), "{out}");
        assert!(out.contains("next attempt passed 1/1"), "{out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: cli/decision-report#report-summarizes-bands-and-outcomes
    #[test]
    fn report_summarizes_bands_and_outcomes() {
        let records = vec![
            rec(
                "triage",
                "fault",
                "task_spec",
                0.95,
                "apply",
                None,
                false,
                true,
                1,
            ),
            rec(
                "triage",
                "next",
                "retry",
                0.95,
                "apply",
                Some("retry"),
                true,
                true,
                1,
            ),
            rec(
                "triage", "fault", "agent", 0.6, "escalate", None, false, true, 2,
            ),
            rec(
                "triage",
                "next",
                "give_up",
                0.6,
                "escalate",
                Some("escalate"),
                true,
                true,
                2,
            ),
            rec(
                "triage",
                "next",
                "retry",
                0.3,
                "defer",
                Some("defer"),
                false,
                true,
                3,
            ),
            rec(
                "prescreen",
                "intervene",
                "proceed",
                0.97,
                "apply",
                Some("skip_consult"),
                true,
                true,
                0,
            ),
            rec(
                "prescreen",
                "intervene",
                "intervene",
                0.8,
                "escalate",
                Some("consult"),
                true,
                true,
                0,
            ),
        ];
        // The retry re-armed t1 after attempt 1; its attempt 2 merged → realized 1/1.
        let receipts = vec![
            receipt("t1", 1, "failed"),
            receipt("t1", 2, "merged"),
            receipt("t1", 3, "failed"),
        ];
        let out = render(&records, &receipts);
        assert!(
            out.contains("decisions: 7 question(s) across 2 checkpoint(s)"),
            "{out}"
        );
        assert!(
            out.contains("triage/next  n=3  apply 1 · escalate 1 · defer 1  mean top-p 0.62"),
            "{out}"
        );
        assert!(out.contains("next attempt passed 1/1"), "{out}");
        assert!(out.contains("top answers: retry 2, give_up 1"), "{out}");
        assert!(out.contains("pre-screen removed 1/2 consult(s)"), "{out}");
        assert!(!out.contains("⚠ uncalibrated"), "{out}");
    }

    // spec: cli/decision-report#uncalibrated-decide-worker-is-flagged
    #[test]
    fn uncalibrated_decide_worker_is_flagged() {
        let records = vec![rec(
            "triage", "fault", "agent", 0.5, "escalate", None, false, false, 1,
        )];
        let out = render(&records, &[]);
        assert!(
            out.contains("⚠ uncalibrated decide worker (1 answer(s)"),
            "{out}"
        );
    }

    #[test]
    fn errors_are_counted_and_not_listed_as_top_answers() {
        let mut r = rec(
            "triage",
            "next",
            "",
            0.0,
            "defer",
            Some("defer"),
            false,
            false,
            1,
        );
        r.error = Some("decide worker timed out".into());
        let out = render(&[r], &[]);
        assert!(out.contains(", 1 error(s)"), "{out}");
        assert!(
            out.contains("top answers: —") && out.contains("actions: defer 1"),
            "{out}"
        );
    }
}
