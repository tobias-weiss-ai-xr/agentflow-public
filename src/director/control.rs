//! The run loop's single entry to the director (spec: director/*).
//!
//! [`Control`] is built once per run from the campaign's `goal.director`
//! (absent ⇒ `None`, an exact no-op) and is called at EVERY decision point
//! through [`Control::at`], which either consults the director worker and
//! applies its validated actions, or journals why it did not
//! (`--no-director`, `rounds_exhausted`, `cost_budget`). The loop then
//! continues as if the director had answered nothing: hot-reload picks up
//! the rewritten `tasks.json`, the re-armed tasks are dispatched by the
//! ordinary scheduler, and the done gate — never the director — decides
//! whether the goal is achieved.
//!
//! The loop never calls the director between decision points; its cost is
//! bounded by the number of decision points, not by attempts (spec:
//! director/director-is-consulted-only-at-decision-points).

use super::actions::{self, parse, Budget, Eval, TasksDoc, Verdict};
use super::journal::{Journal, Record};
use super::prompt::{self, Request};
use crate::config::{Config, Goal, Settings, Worker};
use crate::cost::{attempt_expense, basis, Expense};
use crate::state::{now_ts, Receipt, Store, TaskStatus};
use std::collections::HashMap;
use std::path::Path;

/// Synthetic task id the consultations are receipted under (design D5), so
/// `af cost`, the token ceiling and the wall-clock see the director's spend.
pub const DIRECTOR_TASK_ID: &str = "__director__";

/// Reason codes the journal records (spec:
/// director/director-is-consulted-only-at-decision-points).
pub mod reason {
    pub const DEADLOCK: &str = "deadlock";
    pub const RETRIES_EXHAUSTED: &str = "retries_exhausted";
    pub const GOAL_UNMET: &str = "goal_unmet";
    pub const BUDGET: &str = "budget";
    pub const CHECK: &str = "check";
    /// (f) a decision-layer triage asks for a revision or hands a leaning
    /// (ADR-18): one consultation per reap naming every queued task.
    pub const TRIAGE: &str = "triage";
}

/// What happened at a decision point.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Consulted {
    /// The director worker was actually asked.
    pub consulted: bool,
    /// Why it was not (`--no-director`, `rounds_exhausted`, `cost_budget`).
    pub skipped: Option<String>,
    pub verdicts: Vec<Verdict>,
    /// An applied action added/revised/re-armed a task: the loop must
    /// re-read `tasks.json` and re-scan.
    pub creates_work: bool,
    pub gave_up: bool,
    pub declared_done: bool,
    /// The run-state map was mutated (a re-armed task): persist it.
    pub state_changed: bool,
    /// Transport or write failure (journaled; the loop keeps going).
    pub error: Option<String>,
    /// `error` is a TRANSIENT provider failure (5xx, 429, timeout, transport
    /// drop) that a retry may clear - not a config error (404 unknown model,
    /// 401 bad key) that fails identically forever.
    pub transient_error: bool,
}

/// Whether a director/harness error string names a TRANSIENT provider failure
/// worth retrying (the seat died, not the config). 5xx, 429, transport drops,
/// timeouts and empty responses are transient. 4xx config errors (404 model,
/// 401/403 auth, "Invalid model name") are not: retrying cannot help.
pub fn is_transient_provider_error(err: &str) -> bool {
    let e = err.to_ascii_lowercase();
    let transient = [
        "provider http 500",
        "provider http 502",
        "provider http 503",
        "provider http 504",
        "provider http 429",
        "provider transport",
        "provider read",
        "provider json",
        "provider empty response",
        "timed out",
        "timeout",
        "connection",
        "refused",
        "reset",
        "unreachable",
    ];
    transient.iter().any(|t| e.contains(t))
        && !e.contains("provider http 401")
        && !e.contains("provider http 403")
        && !e.contains("provider http 404")
        && !e.contains("invalid model")
}

impl Consulted {
    pub fn skipped(reason: &str) -> Consulted {
        Consulted {
            consulted: false,
            skipped: Some(reason.to_string()),
            ..Default::default()
        }
    }

    pub fn is_no_op(&self) -> bool {
        !self.consulted && self.verdicts.is_empty()
    }

    /// The human log line for the attempt log / stdout.
    pub fn line(&self) -> String {
        if let Some(sk) = &self.skipped {
            return format!("director: not consulted ({sk})");
        }
        let applied: Vec<&Verdict> = self.verdicts.iter().filter(|v| v.applied).collect();
        let ignored = self.verdicts.len() - applied.len();
        let mut s = format!(
            "director: {} action(s) applied, {} ignored",
            applied.len(),
            ignored
        );
        for v in applied.iter().take(3) {
            s.push_str(&format!("; {}", v.summary));
        }
        if let Some(e) = &self.error {
            s.push_str(&format!("; error: {e}"));
        }
        s
    }
}

/// Per-run director state: goal, worker, hard budgets, journal, prior actions.
pub struct Control {
    goal: Goal,
    worker: Worker,
    budget: Budget,
    journal: Journal,
    prior: Vec<String>,
    enabled: bool,
    done_output: Option<String>,
    /// Next spend (USD) at which the `budget` trigger fires: multiples of
    /// `max_cost_usd / 4`; `None` when no cap is declared.
    next_cost_trigger: Option<f64>,
}

impl Control {
    /// `Some` only when the campaign declares a `goal.director`. The worker
    /// is the ENABLED `workers.json` entry `goal.director.worker` names
    /// (validation guaranteed that at load time).
    pub fn new(cfg: &Config, st: &Settings, enabled: bool) -> Option<Control> {
        let goal = cfg.goal.as_ref()?;
        let d = goal.director.as_ref()?;
        let worker = cfg
            .workers
            .iter()
            .find(|w| w.name == d.worker && w.enabled)?
            .clone();
        let journal = Journal::new(&st.state_dir);
        // Limits are per CAMPAIGN, not per process: a resumed run inherits
        // the rounds and new-task budget its journal shows as consumed.
        let mut budget = Budget::from_director(d);
        let s = journal.summary();
        budget.rounds_used = s.rounds_used;
        budget.tasks_added = s.tasks_added;
        let next_cost_trigger = budget.max_cost_usd.map(|cap| cap / 4.0);
        Some(Control {
            goal: goal.clone(),
            worker,
            budget,
            journal,
            prior: Vec::new(),
            enabled,
            done_output: None,
            next_cost_trigger,
        })
    }

    pub fn enabled(&self) -> bool {
        self.enabled
    }

    pub fn goal(&self) -> &Goal {
        &self.goal
    }

    pub fn journal(&self) -> &Journal {
        &self.journal
    }

    pub fn budget(&self) -> &Budget {
        &self.budget
    }

    pub fn rounds_used(&self) -> u32 {
        self.budget.rounds_used
    }

    pub fn prior(&self) -> &[String] {
        &self.prior
    }

    /// The `af api status --json` `director` object (spec:
    /// director-activity-is-journaled): live budget counters and the journal
    /// path.
    pub fn status_json(&self) -> serde_json::Value {
        let s = self.journal.summary();
        serde_json::json!({
            "rounds_used": self.budget.rounds_used,
            "max_rounds": self.budget.max_rounds,
            "tasks_added": self.budget.tasks_added,
            "max_new_tasks": self.budget.max_new_tasks,
            // The director's own spend, as journaled (measured micros).
            "spent_usd": s.spent_usd,
            "max_cost_usd": self.budget.max_cost_usd,
            "last_reason": s.last_reason,
            "last_skipped": s.last_skipped,
            "journal": self.journal.path(),
            "worker": self.worker.name,
        })
    }

    /// The director seat's model, for operator-facing messages.
    pub fn model_name(&self) -> String {
        self.worker.model.clone()
    }

    /// The `af status` line: consultations used of max, tasks added of max,
    /// last consultation reason. Reads the journal, so it also reflects a
    /// finished run.
    pub fn status_line(&self) -> String {
        let s = self.journal.summary();
        let mut line = format!(
            "director: {}/{} consultations used, {}/{} tasks added",
            self.budget.rounds_used,
            self.budget.max_rounds,
            s.tasks_added,
            self.budget.max_new_tasks
        );
        match (&s.last_reason, &s.last_skipped) {
            (Some(r), Some(sk)) => line.push_str(&format!(", last reason {r} (skipped: {sk})")),
            (Some(r), _) => line.push_str(&format!(", last reason {r}")),
            (None, _) => line.push_str(", not consulted yet"),
        }
        line
    }

    /// Remember the done gate's last output for the next request.
    pub fn set_done_output(&mut self, output: &str) {
        self.done_output = Some(output.to_string());
    }

    /// Re-sum the director's spend from its `__director__` receipts — most
    /// truthful first (`cost::attempt_expense`: measured micros, else the
    /// worker's declared price × tokens). Call before every decision point.
    pub fn refresh_spend(&mut self, receipts: &[Receipt]) {
        self.budget.spent_usd = director_spend_usd(&self.worker, receipts);
    }

    /// The `budget` decision point (d): the CAMPAIGN's spent cost (every
    /// receipt, most-truthful-first) crossed the next multiple of
    /// `max_cost_usd / 4`. Returns the explanation when it did (and
    /// advances the trigger); `None` when no cap is declared or nothing
    /// was crossed.
    pub fn cost_trigger(&mut self, campaign_spent_usd: f64) -> Option<String> {
        let next = self.next_cost_trigger?;
        if campaign_spent_usd < next || next <= 0.0 {
            return None;
        }
        let cap = self.budget.max_cost_usd?;
        let explanation = format!(
            "campaign spend {:.4} USD crossed {:.4} USD of the {:.4} USD director budget",
            campaign_spent_usd, next, cap
        );
        // Advance past every multiple the spend already covers (a single
        // expensive attempt can cross two): one decision point, not two.
        let mut n = next;
        while n <= campaign_spent_usd {
            n += cap / 4.0;
        }
        self.next_cost_trigger = Some(n);
        Some(explanation)
    }

    /// The `check` decision point (e): `check_every_rounds > 0` and the
    /// 1-based loop round `round` is a multiple of it.
    pub fn periodic_due(&self, round: u32) -> bool {
        let every = self.goal.director.as_ref().map_or(0, |d| d.check_every());
        every > 0 && round.is_multiple_of(every)
    }

    /// The decision-point entry. Consults (unless disabled or out of
    /// budget), parses, validates, applies to `tasks.json` + the run-state
    /// (`status`, which the caller persists when `state_changed`) and
    /// journals everything. Never fails the run: every error is journaled
    /// and returned in [`Consulted::error`].
    /// The consultation proper, naming the task ids the decision point is
    /// ABOUT: their receipt history rides along in the request (spec:
    /// director-is-consulted-only-at-decision-points — "names that task and
    /// its receipt history").
    #[allow(clippy::too_many_arguments)]
    pub fn at_focusing(
        &mut self,
        reason: &str,
        explanation: String,
        focus: &[String],
        cfg: &Config,
        status: &mut HashMap<String, TaskStatus>,
        st: &Settings,
        store: &Store,
        cwd: &Path,
        decider: Option<&mut crate::decision::Decider>,
        log: &dyn Fn(&str),
    ) -> Consulted {
        if !self.enabled {
            // spec: director/director-can-be-disabled-per-run — the journal
            // records nothing at all under `--no-director`.
            log("director: --no-director: not consulted");
            return Consulted::skipped("--no-director");
        }
        let receipts = store.load_receipts();
        self.refresh_spend(&receipts);
        let facts = actions::task_facts(cfg, status);
        if let Err(why) = self.budget.may_consult() {
            // The loop proceeds as if the director had answered `give_up`:
            // nothing is rewritten, nothing re-armed.
            let rec = Record::skipped(self.budget.rounds_used + 1, why, explanation, facts);
            let _ = self.journal.append(&rec);
            log(&format!("director: not consulted ({why})"));
            return Consulted::skipped(why);
        }
        // Pre-screen (ADR-18; spec: decisions/director-consults-are-pre-
        // screened): one bounded question in front of the consult, asked
        // only now that the consult WOULD happen. The decide model can only
        // REMOVE a consult — apply-band proceed / declare_done / give_up
        // skip it without a round and without a director record — never add
        // one and never choose the director's action. Everything else
        // (escalate/defer band, any error) consults as today.
        if let Some(d) = decider {
            let b = &self.budget;
            let board = crate::decision::board_summary(
                status,
                &format!(
                    "director rounds used {} of {}, tasks added {} of {}, spent {:.2} USD{}",
                    b.rounds_used,
                    b.max_rounds,
                    b.tasks_added,
                    b.max_new_tasks,
                    b.spent_usd,
                    b.max_cost_usd
                        .map(|c| format!(" of {c:.2}"))
                        .unwrap_or_default()
                ),
            );
            let question = crate::decision::prescreen_question(reason, &explanation, &board);
            let mut rec = d.ask(
                st,
                store,
                "prescreen",
                reason,
                None,
                "intervene",
                &question,
                &crate::decision::PRESCREEN_OPTIONS,
                log,
            );
            let skip = rec.band == crate::decision::Band::Apply.name() && rec.top != "intervene";
            rec.action = Some(if skip { "skip_consult" } else { "consult" }.to_string());
            rec.applied = skip || rec.band != crate::decision::Band::Defer.name();
            rec.note = Some(if skip {
                format!(
                    "consult removed; {} taken as the run's no-work path",
                    rec.top
                )
            } else if rec.error.is_some() {
                "consulted: pre-screen could not decide".to_string()
            } else {
                format!("consulted ({} band)", rec.band)
            });
            let (top, p) = (rec.top.clone(), rec.p);
            d.commit(&rec);
            if skip {
                log(&format!(
                    "director: not consulted (decision model: {top} p={p:.2})"
                ));
                return Consulted::skipped(&format!("decision: {top} (p={p:.2})"));
            }
        }

        // 1) Render + send.
        self.budget.rounds_used += 1;
        let round = self.budget.rounds_used;
        let memory = if self.worker.mcp == Some(true) {
            prompt::memory_snippets(
                &|k| std::env::var(k).ok(),
                &project_name(st),
                &self.goal.statement,
                5,
            )
        } else {
            Vec::new()
        };
        let scopes: Vec<String> = cfg
            .tasks
            .iter()
            .flat_map(|t| t.scope.iter().cloned())
            .collect();
        let repo_map = prompt::repo_map(&st.repo_dir, &scopes);
        let req = Request {
            round,
            reason,
            explanation: explanation.clone(),
            goal: &self.goal,
            done_output: self.done_output.as_deref(),
            facts: &facts,
            budget: &self.budget,
            prior: &self.prior,
            repo_map: repo_map.as_deref(),
        };
        let history: Vec<Receipt> = receipts
            .iter()
            .filter(|r| focus.iter().any(|id| id == &r.task))
            .cloned()
            .collect();
        let user = prompt::render(&req, &memory, &history);
        log(&format!(
            "director: round {round} ({reason}) → worker {}",
            self.worker.name
        ));
        let res = prompt::consult(
            st,
            store,
            &self.worker,
            prompt::SYSTEM_PROMPT,
            &user,
            round,
            cwd,
            log,
        );

        // 2) Everything after the transport is a pure function of the
        // response + campaign files: ledger, parse, validate, apply,
        // journal. Kept separate so it is testable without a worker.
        self.apply_response(
            &res,
            round,
            reason,
            explanation,
            facts,
            cfg,
            status,
            st,
            store,
            log,
        )
    }

    /// Ledger the consultation, then parse → validate → apply → journal a
    /// director response (`res`). Pure over the campaign files: no transport.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn apply_response(
        &mut self,
        res: &prompt::Consulted,
        round: u32,
        reason: &str,
        explanation: String,
        facts: std::collections::BTreeMap<String, actions::TaskFact>,
        cfg: &Config,
        status: &mut HashMap<String, TaskStatus>,
        st: &Settings,
        store: &Store,
        log: &dyn Fn(&str),
    ) -> Consulted {
        // Receipt under the synthetic id: the director's spend counts.
        let _ = store.append_receipt(&Receipt {
            task: DIRECTOR_TASK_ID.to_string(),
            attempt: round,
            worker: self.worker.name.clone(),
            model: self.worker.model.clone(),
            wall_clock_s: res.wall_clock_s,
            tokens: res.tokens,
            turns: res.turns,
            prompt_tokens: res.prompt_tokens,
            completion_tokens: res.completion_tokens,
            ts: now_ts(),
            outcome: if res.error.is_some() {
                "error"
            } else {
                "consulted"
            }
            .to_string(),
            error: res.error.clone(),
            cost_micros: res.cost_micros,
            contracts: None,
            failure_class: None,
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
        });
        self.refresh_spend(&store.load_receipts());

        // 2) Parse + validate (pure) + apply in memory.
        let parsed = parse(&res.text);
        let mut error = res.error.clone();
        if let Some(u) = &parsed.unparseable {
            error.get_or_insert_with(|| format!("unparseable response: {u}"));
        }
        // A transport failure explains an empty/garbled body on its own: it
        // outranks `unparseable` in the journal's `response_status`.
        let response_status = if res.error.is_some() {
            "error"
        } else if parsed.unparseable.is_some() {
            "unparseable"
        } else {
            "ok"
        };
        let mut verdicts: Vec<Verdict> = Vec::new();
        let mut doc = match TasksDoc::load(&st.tasks_file) {
            Ok(d) => d,
            Err(e) => {
                let msg = format!("director: {e}");
                log(&msg);
                let rec = self.record(
                    round,
                    reason,
                    explanation,
                    facts,
                    Some(res.text.clone()),
                    response_status,
                    verdicts,
                    res,
                    Some(msg.clone()),
                );
                let _ = self.journal.append(&rec);
                return Consulted {
                    consulted: true,
                    error: Some(msg),
                    ..Default::default()
                };
            }
        };
        {
            let mut ev = Eval::new(cfg, status, &mut doc, &mut self.budget)
                .in_triage(reason == reason::TRIAGE)
                .in_repo(st.repo_dir.clone());
            verdicts = parsed.entries.into_iter().map(|e| ev.evaluate(e)).collect();
        }
        let file_bound = |v: &Verdict| {
            matches!(
                v.kind.as_str(),
                "add_task" | "spawn_subtask" | "revise_task"
            )
        };
        if verdicts.iter().any(|v| v.applied && file_bound(v)) {
            match doc.write_to(&st.tasks_file, &cfg.workers) {
                Ok(()) => log(&format!(
                    "director: rewrote {} ({} task(s)); hot-reload picks it up",
                    st.tasks_file.display(),
                    doc.task_ids().len()
                )),
                Err(e) => {
                    // Nothing was written: the in-memory edits die with
                    // `doc`; the journal says so for every file-bound action.
                    let msg = format!("director: {e}");
                    log(&msg);
                    error = Some(msg);
                    for v in verdicts.iter_mut().filter(|v| v.applied && file_bound(v)) {
                        v.applied = false;
                        v.reason = Some("write failed".to_string());
                        v.summary = format!("{} ignored (write failed)", v.kind);
                    }
                }
            }
        }
        // Run-state changes (retry_with_hint) are independent of the file
        // write; commit the ones whose verdict stayed applied.
        let mut state_changed = false;
        for v in verdicts.iter_mut() {
            if v.applied {
                if let Some(c) = v.state.take() {
                    actions::commit(&c, status);
                    state_changed = true;
                }
            }
        }

        // 3) Journal + bookkeeping.
        let rec = self.record(
            round,
            reason,
            explanation,
            facts,
            Some(res.text.clone()),
            response_status,
            verdicts.clone(),
            res,
            error.clone(),
        );
        let _ = self.journal.append(&rec);
        let line = Consulted {
            consulted: true,
            skipped: None,
            // Work = something dispatchable appeared: a re-armed task (state
            // changed), a new one — or, under triage, the revise the worker's
            // verdict asked for. Elsewhere a revise changes a task's text, not
            // its schedulability — counting it re-consulted the same deadlock
            // every poll until the rounds were gone.
            creates_work: state_changed
                || verdicts.iter().any(|v| {
                    v.applied
                        && (matches!(v.kind.as_str(), "add_task" | "spawn_subtask")
                            || (v.kind == "revise_task" && reason == reason::TRIAGE))
                }),
            gave_up: verdicts.iter().any(|v| v.applied && v.kind == "give_up"),
            declared_done: verdicts
                .iter()
                .any(|v| v.applied && v.kind == "declare_done"),
            verdicts,
            state_changed,
            error: error.clone(),
            transient_error: error.as_deref().is_some_and(is_transient_provider_error),
        };
        log(&line.line());
        self.prior.extend(
            line.verdicts
                .iter()
                .filter(|v| v.applied)
                .map(|v| format!("round {round} ({reason}): {}", v.summary)),
        );
        line
    }

    #[allow(clippy::too_many_arguments)]
    fn record(
        &self,
        round: u32,
        reason: &str,
        explanation: String,
        facts: std::collections::BTreeMap<String, actions::TaskFact>,
        raw: Option<String>,
        response_status: &str,
        verdicts: Vec<Verdict>,
        res: &prompt::Consulted,
        error: Option<String>,
    ) -> Record {
        Record {
            ts: now_ts(),
            round,
            reason: reason.to_string(),
            explanation,
            tasks: facts,
            worker: self.worker.name.clone(),
            raw_response: raw,
            skipped: None,
            response_status: response_status.to_string(),
            actions: verdicts,
            tokens: res.tokens,
            cost_micros: res.cost_micros,
            wall_clock_s: res.wall_clock_s,
            error,
        }
    }
}

use crate::harness::project_name;

/// The director's spend so far: `__director__` receipts folded through
/// `cost::attempt_expense` (measured micros outrank the declared price ×
/// tokens), USD. A `Sized`-only worker yields no dollars (unknown ≠ 0).
pub fn director_spend_usd(worker: &Worker, receipts: &[Receipt]) -> f64 {
    let all_declared: Vec<_> = [basis(worker.params_b, worker.price_per_mtok_usd)]
        .into_iter()
        .flatten()
        .collect();
    receipts
        .iter()
        .filter(|r| r.task == DIRECTOR_TASK_ID)
        .filter_map(|r| {
            match attempt_expense(
                r.cost_micros,
                basis(worker.params_b, worker.price_per_mtok_usd),
                r.tokens,
                &all_declared,
            ) {
                Some(Expense::Usd { micros, .. }) => Some(micros as f64 / 1_000_000.0),
                _ => None,
            }
        })
        .sum()
}

/// The CAMPAIGN's spend so far: every receipt, each on its own worker's
/// basis (measured micros, else declared price × tokens), USD. Sized-only
/// and unknown receipts contribute nothing (unknown ≠ 0). The `budget`
/// decision point watches this number (spec: director-is-consulted-only-
/// at-decision-points (d)).
pub fn campaign_spend_usd(cfg: &Config, receipts: &[Receipt]) -> f64 {
    let bases: Vec<(String, Option<crate::cost::Basis>)> = cfg
        .workers
        .iter()
        .map(|w| (w.name.clone(), basis(w.params_b, w.price_per_mtok_usd)))
        .collect();
    let all_declared: Vec<_> = bases.iter().filter_map(|(_, b)| *b).collect();
    receipts
        .iter()
        .filter_map(|r| {
            let worker = cfg.workers.iter().find(|w| w.name == r.worker)?;
            match attempt_expense(
                r.cost_micros,
                basis(worker.params_b, worker.price_per_mtok_usd),
                r.tokens,
                &all_declared,
            ) {
                Some(Expense::Usd { micros, .. }) => Some(micros as f64 / 1_000_000.0),
                _ => None,
            }
        })
        .sum()
}

/// The decision points a dry run reports (spec: cli/run-commands — "print
/// the decision points at which the director would be consulted"): nothing
/// is sent.
pub fn dry_run_lines(cfg: &Config, status: &HashMap<String, TaskStatus>) -> Vec<String> {
    let Some(goal) = cfg.goal.as_ref() else {
        return Vec::new();
    };
    let Some(d) = goal.director.as_ref() else {
        return Vec::new();
    };
    let facts = actions::task_facts(cfg, status);
    let failed: Vec<&str> = facts
        .values()
        .filter(|f| f.status == "failed")
        .map(|f| f.id.as_str())
        .collect();
    let mut out = vec![format!(
        "director: worker {} (goal: {})",
        d.worker,
        truncate(&goal.statement, 80)
    )];
    out.push(
        "director: consulted only at decision points — (a) deadlock, (b) a task exhausts its retries"
            .to_string(),
    );
    out.push(format!(
        "director: (c) all tasks done but the done gate `{}` fails, (d) campaign spend crosses each quarter of {}, (e){}",
        goal.done,
        d.cost_cap().map_or("no cap".to_string(), |c| format!("{c} USD")),
        if d.check_every() > 0 {
            format!(" every {} dispatch round(s)", d.check_every())
        } else {
            " never".to_string()
        }
    ));
    if !failed.is_empty() {
        out.push(format!(
            "director: failed now: {} — a deadlock over them would be the first consultation",
            failed.join(", ")
        ));
    }
    out
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let t: String = s.chars().take(max).collect();
        format!("{t}…")
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn transient_provider_error_classification() {
        // the 2026-12-06 litellm 500 that ended the parity campaign:
        assert!(super::is_transient_provider_error(
            "harness: provider http 500: litellm.InternalServerError: OpenAIException"
        ));
        assert!(super::is_transient_provider_error(
            "harness: provider http 429: RateLimitError"
        ));
        assert!(super::is_transient_provider_error(
            "harness: provider http 503: Service Unavailable"
        ));
        assert!(super::is_transient_provider_error(
            "harness: provider transport: Connection refused"
        ));
        assert!(super::is_transient_provider_error(
            "harness: request timed out after 300s"
        ));
        // config errors: retrying cannot help
        assert!(!super::is_transient_provider_error(
            "harness: provider http 404: model not found"
        ));
        assert!(!super::is_transient_provider_error(
            "harness: provider http 401: invalid api key"
        ));
        assert!(!super::is_transient_provider_error(
            "{'error': '/chat/completions: Invalid model name passed in request'}"
        ));
        assert!(!super::is_transient_provider_error(""));
    }

    use super::*;
    use crate::config::TasksFile;

    const WORKERS: &str = r#"{"defaults":{"max_attempts":2,"accept_timeout_s":10},"workers":[
        {"name":"w1","provider":"openai","model":"gpt-4o","params_b":8,"enabled":true,"cli":"unused"},
        {"name":"boss","provider":"openai","model":"gpt-4o","price_per_mtok_usd":10.0,"enabled":true,"cli":"builtin","api_base":"http://127.0.0.1:9/v1"}
    ]}"#;

    const GOAL: &str = r#"{"statement":"ship it","done":"test -f x","director":{"worker":"boss"}}"#;

    fn tasks_json(goal: &str) -> String {
        format!(
            r#"{{"goal":{goal},"tasks":[
                {{"id":"t1","title":"one","deps":[],"scope":["src/"],"accept":"true"}},
                {{"id":"t2","title":"two","deps":["t1"],"scope":["src/"],"accept":"true"}}
            ]}}"#
        )
    }

    fn cfg_with(goal: &str) -> Config {
        let tasks = tasks_json(goal);
        let tf: TasksFile = serde_json::from_str(&tasks).unwrap();
        let workers = crate::config::load_workers_str(WORKERS).unwrap().workers;
        crate::config::validate(&tf.tasks, &workers).unwrap();
        Config {
            goal: tf.goal,
            tasks: tf.tasks.clone(),
            by_id: tf.tasks.iter().map(|t| (t.id.clone(), t.clone())).collect(),
            workers,
            ..Default::default()
        }
    }

    fn settings(dir: &Path) -> Settings {
        Settings {
            repo_dir: dir.to_path_buf(),
            state_dir: dir.join("state"),
            tasks_file: dir.join("tasks.json"),
            ..Settings::from_env()
        }
    }

    fn receipt(micros: Option<u64>, tokens: Option<u64>, task: &str) -> Receipt {
        Receipt {
            task: task.into(),
            attempt: 1,
            worker: "boss".into(),
            model: "m".into(),
            wall_clock_s: 0.1,
            tokens,
            turns: Some(1),
            prompt_tokens: None,
            completion_tokens: None,
            ts: 0,
            outcome: "consulted".into(),
            error: None,
            cost_micros: micros,
            contracts: None,
            failure_class: None,
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
        }
    }

    // spec: config/campaign-goal-block#absent-goal-is-a-no-op
    #[test]
    fn no_goal_or_no_director_means_no_control() {
        let dir = std::env::temp_dir().join(format!("af-ctl-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = settings(&dir);
        // goal without director
        let cfg = cfg_with(r#"{"statement":"ship it","done":"true"}"#);
        assert!(Control::new(&cfg, &st, true).is_none());
        // no goal at all
        let cfg = Config::default();
        assert!(Control::new(&cfg, &st, true).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn control_binds_the_named_enabled_worker_and_limits() {
        let dir = std::env::temp_dir().join(format!("af-ctl-bind-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = settings(&dir);
        let cfg = cfg_with(
            r#"{"statement":"ship it","done":"test -f x","director":{"worker":"boss","max_rounds":2,"max_new_tasks":3,"check_every_rounds":4,"max_cost_usd":2.0}}"#,
        );
        let c = Control::new(&cfg, &st, true).unwrap();
        assert_eq!(c.goal().done, "test -f x");
        assert_eq!(c.worker.name, "boss");
        assert_eq!(c.budget().max_rounds, 2);
        assert_eq!(c.budget().max_new_tasks, 3);
        assert!(c.periodic_due(4) && c.periodic_due(8) && !c.periodic_due(1) && !c.periodic_due(5));
        assert!(c.enabled());
        assert!(c.journal().path().ends_with("director.jsonl"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // spec: director/director-is-consulted-only-at-decision-points#cost-crosses-a-budget-fraction
    #[test]
    fn cost_trigger_fires_at_each_quarter_of_the_cap() {
        let dir = std::env::temp_dir().join(format!("af-ctl-cost-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = settings(&dir);
        let cfg = cfg_with(
            r#"{"statement":"ship it","done":"true","director":{"worker":"boss","max_cost_usd":2.0}}"#,
        );
        let mut c = Control::new(&cfg, &st, true).unwrap();
        // No spend yet.
        assert!(c.cost_trigger(0.0).is_none());
        // $0.40 spent (< $0.50): no trigger.
        assert!(c.cost_trigger(0.40).is_none());
        // $0.60: crossed the first quarter of the $2 cap.
        let why = c.cost_trigger(0.60).unwrap();
        assert!(
            why.contains("0.6000") && why.contains("0.5000") && why.contains("2.0000"),
            "{why}"
        );
        assert!(c.cost_trigger(0.70).is_none(), "fires once per multiple");
        // A single jump over two multiples is ONE decision point naming the
        // first crossed multiple; the trigger then sits past both.
        assert!(c.cost_trigger(1.60).unwrap().contains("1.0000"));
        assert!(c.cost_trigger(1.70).is_none());
        assert!(c.cost_trigger(2.10).unwrap().contains("2.0000"));
        assert!(c.cost_trigger(2.40).is_none());
        assert!(
            c.cost_trigger(2.60).unwrap().contains("2.5000"),
            "quarters keep coming past the cap"
        );
        // No cap declared ⇒ never.
        let cfg2 =
            cfg_with(r#"{"statement":"ship it","done":"true","director":{"worker":"boss"}}"#);
        let mut c2 = Control::new(&cfg2, &st, true).unwrap();
        assert!(c2.cost_trigger(9_000_000.0).is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn spend_is_folded_most_truthful_first_and_only_for_the_director() {
        let dir = std::env::temp_dir().join(format!("af-ctl-spend-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = settings(&dir);
        let cfg = cfg_with(r#"{"statement":"ship it","done":"true","director":{"worker":"boss"}}"#);
        let c = Control::new(&cfg, &st, true).unwrap();
        let w = &c.worker;
        // Estimated from the declared price: 100k tokens × $10/M = $1.00 …
        let est = receipt(None, Some(100_000), DIRECTOR_TASK_ID);
        assert!((director_spend_usd(w, &[est]) - 1.0).abs() < 1e-9);
        // … but a measured micros value wins: 250_000 → $0.25.
        let measured = receipt(Some(250_000), Some(100_000), DIRECTOR_TASK_ID);
        assert!((director_spend_usd(w, std::slice::from_ref(&measured)) - 0.25).abs() < 1e-9);
        // Other tasks' receipts never count; no tokens + no micros = unknown, not $0.
        let other = receipt(Some(9_000_000), None, "t1");
        let unknown = receipt(None, None, DIRECTOR_TASK_ID);
        assert!((director_spend_usd(w, &[other, unknown, measured]) - 0.25).abs() < 1e-9);
        assert_eq!(director_spend_usd(w, &[]), 0.0);
        // Campaign spend: every receipt on its OWN worker's basis.
        let mut r_t1 = receipt(None, Some(1), "t1");
        r_t1.worker = "w1".into();
        let r_boss = receipt(None, Some(50_000), DIRECTOR_TASK_ID);
        // w1 declares only params_b ⇒ a ratio, no dollars; boss: 50k ×
        // $10/M = $0.50.
        assert!((campaign_spend_usd(&cfg, std::slice::from_ref(&r_boss)) - 0.50).abs() < 1e-9);
        // A measured micros value on w1's receipt is real money regardless.
        r_t1.cost_micros = Some(100_000);
        assert!((campaign_spend_usd(&cfg, &[r_t1.clone(), r_boss]) - 0.60).abs() < 1e-9);
        let mut r_unknown = receipt(None, None, "t9");
        r_unknown.worker = "nobody".into();
        assert_eq!(campaign_spend_usd(&cfg, &[r_unknown]), 0.0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A campaign directory with `tasks.json` written from `cfg` and a
    /// `Control` over it — the `apply_response` fixture.
    fn applied(
        dir: &Path,
        cfg: &Config,
        status: &mut HashMap<String, TaskStatus>,
        res: &prompt::Consulted,
        reason: &str,
    ) -> (Consulted, Store) {
        let st = settings(dir);
        let _ = std::fs::create_dir_all(&st.state_dir);
        let store = Store::new(st.state_dir.clone());
        let mut c = Control::new(cfg, &st, true).unwrap();
        let facts = prompt::facts_for(cfg, status);
        let out = c.apply_response(
            res,
            1,
            reason,
            "because".into(),
            facts,
            cfg,
            status,
            &st,
            &store,
            &|_| {},
        );
        (out, store)
    }

    fn answered(text: &str, error: Option<&str>) -> prompt::Consulted {
        prompt::Consulted {
            text: text.into(),
            tokens: Some(120),
            prompt_tokens: Some(100),
            completion_tokens: Some(20),
            turns: Some(1),
            cost_micros: Some(1_200),
            wall_clock_s: 0.5,
            error: error.map(str::to_string),
        }
    }

    #[test]
    fn apply_response_ledgers_parses_applies_and_journals() {
        let dir = std::env::temp_dir().join(format!("af-ctl-apply-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let cfg = cfg_with(GOAL);
        std::fs::write(dir.join("tasks.json"), tasks_json(GOAL)).unwrap();
        let mut status: HashMap<String, TaskStatus> = HashMap::new();
        status.entry("t2".to_string()).or_default().state = crate::config::TaskState::Failed;
        // (1) A file-bound action: the task list is rewritten, the journal
        // and the __director__ receipt ledger the consultation.
        let (out, store) = applied(
            &dir,
            &cfg,
            &mut status,
            &answered(
                r#"[{"kind":"add_task","id":"t9","title":"gap","scope":["src/"],"accept":"true"},
                    {"kind":"retry_with_hint","id":"t2","hint":"run cargo fmt first"}]"#,
                None,
            ),
            reason::DEADLOCK,
        );
        assert!(
            out.consulted && out.creates_work && out.state_changed,
            "{out:?}"
        );
        assert_eq!(out.verdicts.len(), 2);
        assert!(out.verdicts.iter().all(|v| v.applied), "{:?}", out.verdicts);
        assert_eq!(out.error, None);
        let doc = TasksDoc::load(&settings(&dir).tasks_file).unwrap();
        assert_eq!(doc.task_ids(), vec!["t1", "t2", "t9"]);
        assert_eq!(status["t2"].state, crate::config::TaskState::Ready);
        assert_eq!(status["t2"].hint.as_deref(), Some("run cargo fmt first"));
        let receipts = store.load_receipts();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].task, DIRECTOR_TASK_ID);
        assert_eq!(receipts[0].outcome, "consulted");
        assert_eq!(receipts[0].cost_micros, Some(1_200));
        assert_eq!(receipts[0].tokens, Some(120));
        let j = Journal::new(&settings(&dir).state_dir).read_all();
        assert_eq!(j.len(), 1);
        assert_eq!(j[0].response_status, "ok");
        assert_eq!(j[0].reason, reason::DEADLOCK);
        assert_eq!(j[0].tasks_added(), 1);
        assert_eq!(j[0].cost_micros, Some(1_200));
        assert!(j[0]
            .raw_response
            .as_deref()
            .unwrap()
            .contains("\"retry_with_hint\""));
        // The director's own spend now counts against its cost cap.
        let mut c = Control::new(&cfg, &settings(&dir), true).unwrap();
        c.budget.spent_usd = 0.0;
        c.refresh_spend(&receipts);
        assert!((c.budget.spent_usd - 0.0012).abs() < 1e-9);
        // (2) give_up / declare_done flags and the "prior actions" list.
        let (out, _) = applied(
            &dir,
            &cfg,
            &mut status,
            &answered(
                r#"[{"kind":"give_up","reason":"no idea"},{"kind":"declare_done"}]"#,
                None,
            ),
            reason::GOAL_UNMET,
        );
        assert!(out.gave_up && out.declared_done && !out.creates_work);
        // (3) A transport error is journaled as `error`, not fatal.
        let (out, store) = applied(
            &dir,
            &cfg,
            &mut status,
            &answered("", Some("agent exited NonZero (code 1)")),
            reason::DEADLOCK,
        );
        assert_eq!(out.error.as_deref(), Some("agent exited NonZero (code 1)"));
        assert!(out.verdicts.is_empty());
        assert_eq!(store.load_receipts().last().unwrap().outcome, "error");
        let j = Journal::new(&settings(&dir).state_dir).read_all();
        assert_eq!(j.last().unwrap().response_status, "error");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // A revised task is not a dispatchable one: only a state change or a new
    // task is. Counting a revise as work made the loop re-consult the same
    // deadlock every poll — one campaign burned 21 of 24 rounds in nine minutes,
    // each "applying" a revise to a task that stayed failed.
    #[test]
    fn a_revise_alone_does_not_count_as_new_work() {
        let dir = std::env::temp_dir().join(format!("af-ctl-revise-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("state")).unwrap();
        let st = settings(&dir);
        let store = Store::new(st.state_dir.clone());
        std::fs::write(dir.join("tasks.json"), tasks_json(GOAL)).unwrap();
        let cfg = cfg_with(GOAL);
        let mut status = HashMap::from([(
            "t1".to_string(),
            TaskStatus {
                state: crate::config::TaskState::Ready,
                ..Default::default()
            },
        )]);
        let mut c = Control::new(&cfg, &st, true).unwrap();
        let revise = r#"[{"kind":"revise_task","id":"t1","title":"one revised"}]"#;
        let out = c.apply_response(
            &answered(revise, None),
            1,
            reason::DEADLOCK,
            "because".into(),
            prompt::facts_for(&cfg, &status),
            &cfg,
            &mut status,
            &st,
            &store,
            &|_| {},
        );
        assert!(out.verdicts[0].applied, "{:?}", out.verdicts);
        assert!(
            !out.state_changed && !out.creates_work,
            "the board is as it was"
        );
        // The revision still reaches tasks.json — the hot-reload is mtime-gated.
        let doc = TasksDoc::load(&st.tasks_file).unwrap();
        assert!(doc.render().contains("one revised"), "{}", doc.render());
        // …while under triage the same revise IS the re-arm the worker asked for.
        let out = c.apply_response(
            &answered(revise, None),
            2,
            reason::TRIAGE,
            "t1: needs_revision".into(),
            prompt::facts_for(&cfg, &status),
            &cfg,
            &mut status,
            &st,
            &store,
            &|_| {},
        );
        assert!(out.creates_work, "{:?}", out.verdicts);
        // A new task IS work.
        let add =
            // scoped apart from the Ready t1 — an overlapping add without a dep is ignored
            r#"[{"kind":"add_task","id":"t9","title":"gap","scope":["gap/"],"accept":"true"}]"#;
        let out = c.apply_response(
            &answered(add, None),
            3,
            reason::DEADLOCK,
            "because".into(),
            prompt::facts_for(&cfg, &status),
            &cfg,
            &mut status,
            &st,
            &store,
            &|_| {},
        );
        assert!(out.creates_work, "{:?}", out.verdicts);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_response_reports_file_failures_without_losing_the_journal() {
        let dir = std::env::temp_dir().join(format!("af-ctl-files-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg =
            cfg_with(r#"{"statement":"ship it","done":"test -f x","director":{"worker":"boss"}}"#);
        let mut status = HashMap::new();
        let add =
            r#"[{"kind":"add_task","id":"t9","title":"gap","scope":["src/"],"accept":"true"}]"#;
        // Unreadable tasks.json at consult time: journaled with the error,
        // nothing applied, the round still counts.
        std::fs::write(dir.join("tasks.json"), "{ not json").unwrap();
        std::fs::create_dir_all(dir.join("state")).unwrap();
        let st = settings(&dir);
        let store = Store::new(st.state_dir.clone());
        let mut c = Control::new(&cfg, &st, true).unwrap();
        let facts = prompt::facts_for(&cfg, &status);
        let out = c.apply_response(
            &answered(add, None),
            1,
            reason::DEADLOCK,
            "because".into(),
            facts,
            &cfg,
            &mut status,
            &st,
            &store,
            &|_| {},
        );
        assert!(out.consulted && !out.creates_work);
        assert!(
            out.error.as_deref().unwrap().contains("tasks.json"),
            "{:?}",
            out.error
        );
        assert!(out.verdicts.is_empty());
        let j = Journal::new(&st.state_dir).read_all();
        assert_eq!(j.len(), 1);
        assert!(j[0].error.as_deref().unwrap().contains("tasks.json"));
        assert_eq!(j[0].response_status, "ok");
        // The consumed round is the campaign's: a fresh Control sees it.
        assert_eq!(c.rounds_used(), 0);
        assert_eq!(Control::new(&cfg, &st, true).unwrap().rounds_used(), 1);
        // A write that would not re-load (no enabled workers ⇒ the rewrite
        // fails validation) flips every file-bound verdict to ignored.
        std::fs::write(dir.join("tasks.json"), tasks_json(GOAL)).unwrap();
        let mut broken = cfg.clone();
        broken.workers = Vec::new();
        let mut c = Control::new(&cfg, &st, true).unwrap();
        let facts = prompt::facts_for(&cfg, &status);
        let out = c.apply_response(
            &answered(add, None),
            2,
            reason::DEADLOCK,
            "because".into(),
            facts,
            &broken,
            &mut status,
            &st,
            &store,
            &|_| {},
        );
        assert!(!out.creates_work && !out.verdicts[0].applied);
        assert!(out.error.is_some());
        assert_eq!(out.verdicts[0].reason.as_deref(), Some("write failed"));
        assert!(out.verdicts[0].summary.contains("ignored (write failed)"));
        // The file on disk is untouched (still the two hand-written tasks).
        let doc = TasksDoc::load(&st.tasks_file).unwrap();
        assert_eq!(doc.task_ids(), vec!["t1", "t2"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn consulted_line_summarizes_applied_and_ignored() {
        let v = |kind: &str, applied: bool, summary: &str| Verdict {
            kind: kind.into(),
            applied,
            reason: None,
            summary: summary.into(),
            state: None,
        };
        let c = Consulted::skipped("--no-director");
        assert!(c.is_no_op() && !c.consulted);
        assert_eq!(c.line(), "director: not consulted (--no-director)");
        let c = Consulted {
            consulted: true,
            verdicts: vec![
                v("add_task", true, "added task t9"),
                v("revise_task", false, "revise_task ignored"),
                v("give_up", true, "gave up"),
            ],
            gave_up: true,
            error: Some("x".into()),
            ..Default::default()
        };
        assert_eq!(
            c.line(),
            "director: 2 action(s) applied, 1 ignored; added task t9; gave up; error: x"
        );
        assert_eq!(DIRECTOR_TASK_ID, "__director__");
        // dry-run lines mention the worker and the decision points.
        let cfg = cfg_with(
            r#"{"statement":"ship it","done":"test -f x","director":{"worker":"boss","check_every_rounds":3,"max_cost_usd":5.0}}"#,
        );
        let lines = dry_run_lines(&cfg, &HashMap::new());
        assert!(
            lines[0].contains("boss") && lines[0].contains("ship it"),
            "{lines:?}"
        );
        assert!(lines[1].contains("deadlock"), "{lines:?}");
        assert!(
            lines[2].contains("every 3 dispatch round(s)")
                && lines[2].contains("5 USD")
                && lines[2].contains("test -f x"),
            "{lines:?}"
        );
        assert!(dry_run_lines(&Config::default(), &HashMap::new()).is_empty());
        // status line / json before any consultation.
        let dir = std::env::temp_dir().join(format!("af-ctl-status-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let st = settings(&dir);
        let c = Control::new(&cfg, &st, true).unwrap();
        assert!(
            c.status_line()
                .contains("0/8 consultations used, 0/20 tasks added, not consulted yet"),
            "{}",
            c.status_line()
        );
        let j = c.status_json();
        assert_eq!(j["rounds_used"], 0);
        assert_eq!(j["max_rounds"], 8);
        assert_eq!(j["max_new_tasks"], 20);
        assert_eq!(j["max_cost_usd"], 5.0);
        assert!(j["journal"].as_str().unwrap().ends_with("director.jsonl"));
        assert_eq!(j["worker"], "boss");
        // A resumed run inherits the consumed limits from the journal
        // (spec: director-autonomy-is-bounded — the limits are the
        // campaign's, not the process's), and status reflects them.
        let facts = super::super::prompt::facts_for(&cfg, &HashMap::new());
        let v = crate::director::actions::Verdict {
            kind: "add_task".into(),
            applied: true,
            reason: None,
            summary: "added task t9".into(),
            state: None,
        };
        c.journal
            .append(&Record {
                round: 1,
                reason: reason::DEADLOCK.into(),
                explanation: "x".into(),
                tasks: facts.clone(),
                worker: "boss".into(),
                raw_response: Some("[]".into()),
                response_status: "ok".into(),
                actions: vec![v],
                cost_micros: Some(250_000),
                skipped: None,
                ..Record::skipped(1, "x", "y".into(), facts.clone())
            })
            .unwrap();
        let resumed = Control::new(&cfg, &st, true).unwrap();
        assert_eq!((resumed.rounds_used(), resumed.budget.tasks_added), (1, 1));
        assert!(
            resumed
                .status_line()
                .contains("1/8 consultations used, 1/20 tasks added, last reason deadlock"),
            "{}",
            resumed.status_line()
        );
        assert_eq!(resumed.status_json()["spent_usd"], 0.25);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
