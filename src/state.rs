//! State: atomic JSON persistence of task status + cost receipts.
//!
//! Writes go to a unique temp file (per-process id + a process-global atomic
//! sequence), are fsync'd, then atomically renamed over `run-state.json` — so
//! even several attempt threads saving at once can never corrupt the readable
//! state. A state file that exists but does not parse is reported, never
//! silently treated as an empty campaign (ADR-3, ch. 6.2 of arc42).

use crate::config::TaskState;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

// `Eq` is NOT derivable since the phase may carry a `ParkedMerge` (f64
// wall clock): `PartialEq` is all the state comparisons need.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskStatus {
    pub state: TaskState,
    pub attempts: u32,
    pub last_error: Option<String>,
    /// Journal: the furthest phase this task's current attempt reached
    /// (effect sandwich, pi-durable). `None` on legacy state files and
    /// between attempts — `resume_action` maps it to `RerunAgent`.
    #[serde(default)]
    pub phase: Option<AttemptPhase>,
    /// Unix ts when the running attempt was dispatched. Persisted BEFORE the
    /// agent spawns, so a killed orchestrator still leaves behind the moment
    /// the attempt started — the only thing that makes its spend measurable.
    #[serde(default)]
    pub attempt_started_ts: Option<u64>,
    /// The worker that attempt was dispatched to: the task state is the only
    /// place a killed orchestrator's choice survives.
    #[serde(default)]
    pub attempt_worker: Option<String>,
    /// The attempt number DISPATCH counted in `attempts` when it started the
    /// current attempt. Dispatch writes it in the same save that marks the
    /// task `running` — BEFORE the agent spawns — so the started attempt is
    /// already on disk when the orchestrator dies: the run that STARTED an
    /// attempt owns its count, and neither `reap` nor the startup heal counts
    /// it a second time (r17-attempt-counted-at-dispatch). Whoever observes
    /// the attempt's end (`reap`, the heal) clears it.
    ///
    /// `None` means "this running attempt has not been counted yet": a state
    /// file written before this change, or before dispatch's first save. `reap`
    /// and the heal then count it themselves, exactly once, so an upgrade
    /// never hands a crashed attempt a free retry.
    #[serde(default)]
    pub dispatched_attempt: Option<u32>,
    /// Director hint (spec: director/director-actions-are-validated-before-they-take-effect):
    /// a `retry_with_hint` re-arms an exhausted task with this text, which
    /// the next attempts render into the prompt's `{{#CONTEXT}}` section.
    /// `None` on legacy state files and for every task the director never
    /// touched.
    #[serde(default)]
    pub hint: Option<String>,
    /// Extra attempts a `retry_with_hint` granted on top of
    /// `max_attempts` (at most `max_attempts`, i.e. `2×` in total). `None`
    /// = no grant; a second grant on the same task is refused.
    #[serde(default)]
    pub hint_budget: Option<u32>,
    /// Decision-layer escalation flag (spec: scheduling/cascade-escalation-
    /// routing, ADR-18): the next attempt that runs an agent dispatches on
    /// the task's LAST cascade entry regardless of the attempt number, then
    /// the flag is cleared. Never consumed by a gate-only retry.
    #[serde(default)]
    pub cascade_top: bool,
    /// The base branch THIS attempt was cut from (spec:
    /// worktree/merge-target-is-pinned-per-attempt): the branch pinned for
    /// the task's repository in `repos.json`, else the checkout's current
    /// branch observed when the worktree was created. Persisted when the
    /// worktree is created, so a restart's resume merge targets exactly the
    /// same branch; `None` on legacy state files and never-dispatched tasks
    /// (every reader falls back to the checkout's current branch, the
    /// pre-pin behavior).
    #[serde(default)]
    pub base_branch: Option<String>,
    /// Credits earned for failures that produced NO verdict on the work: a
    /// gate that could not evaluate it (host fault) or an attempt an
    /// orchestrator exit interrupted. Raises [`attempt_ceiling`](Self::
    /// attempt_ceiling) by one each, capped at [`BUDGET_CREDIT_MAX`]. Absent
    /// in an older state file = 0, exactly as before this field existed.
    #[serde(default)]
    pub budget_credit: u8,
    /// How many times an orchestrator exit has interrupted THIS task. Counts
    /// toward the interruption credit only up to
    /// [`INTERRUPTION_CREDIT_MAX`]; beyond that an interruption spends the
    /// budget like any other failure. Absent in an older state file = 0.
    #[serde(default)]
    pub interruptions: u8,
}

/// Everything the eventual `merged` receipt needs about a PARKED attempt
/// (spec: worktree/a-blocked-merge-parks-the-attempt): the gate passed, but
/// the merge was refused for a non-conflict reason, so the attempt waits —
/// no receipt, no attempt spent — while the loop retries ONLY the merge.
/// The spend and provenance captured before the park persist HERE, inside
/// the task's run-state entry (as the `merge_blocked` phase's payload —
/// never a parallel file), so the receipt the parked merge eventually
/// writes is complete even across a restart.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ParkedMerge {
    /// The worker that ran the attempt (the receipt's `worker`).
    #[serde(default)]
    pub worker: String,
    /// The worker's configured model (the receipt's `model`).
    #[serde(default)]
    pub model: String,
    /// What the attempt spent, lifted from the agent CLI's JSON transcript
    /// (`None` in text mode) — the receipt's spend fields, unchanged.
    #[serde(default)]
    pub tokens: Option<u64>,
    #[serde(default)]
    pub turns: Option<u32>,
    #[serde(default)]
    pub prompt_tokens: Option<u64>,
    #[serde(default)]
    pub completion_tokens: Option<u64>,
    #[serde(default)]
    pub cost_micros: Option<u64>,
    /// Wall clock measured for the attempt up to the park (the same span
    /// `execute_task` records on a receipt).
    #[serde(default)]
    pub wall_clock_s: f64,
    /// Provenance captured before the park: the merge-target commit the
    /// attempt branch was cut from, and the proof of the gate run that
    /// passed.
    #[serde(default)]
    pub base_commit: Option<String>,
    #[serde(default)]
    pub gate: Option<GateProof>,
    /// Per-contract verdicts read from the worktree's `accept_report.json`
    /// while the worktree still existed (the file is uncommitted, so a
    /// worktree rebuilt after a restart would not have it).
    #[serde(default)]
    pub contracts: Option<Vec<ContractVerdict>>,
    /// The CURRENT block reason (the git error that refused the merge).
    /// Mirrored in `last_error` as `waiting: merge blocked (<reason>)`.
    #[serde(default)]
    pub reason: String,
    /// Unix ts: the merge retry is due NO EARLIER than this — `retry_delay_s`
    /// after the previous try (set at park time, refreshed at every re-park).
    #[serde(default)]
    pub due_ts: u64,
}

impl TaskStatus {
    /// Attempts this task may spend in total: the configured `max_attempts`
    /// plus any director-granted `hint_budget`, plus the earned
    /// [`budget_credit`](Self::budget_credit). Every "exhausted?" check
    /// (scheduler readiness, reap, startup heal) goes through here so a
    /// re-armed task is dispatched and judged consistently everywhere.
    pub fn attempt_ceiling(&self, max_attempts: u32) -> u32 {
        max_attempts
            .saturating_add(self.hint_budget.unwrap_or(0))
            .saturating_add(u32::from(self.budget_credit))
    }

    /// Earn one BUDGET CREDIT for a failure that was not the worker's fault
    /// and produced no verdict: a gate that could not evaluate the work, or
    /// an attempt an orchestrator exit interrupted. Bounded at
    /// [`BUDGET_CREDIT_MAX`] so a permanently broken host cannot turn into a
    /// retry loop.
    ///
    /// A credit RAISES THE CEILING; it never refunds an attempt number. The
    /// receipts keep their monotonic numbering (r17-attempt-counted-at-dispatch)
    /// and the attempt still counts toward cost totals — only the ceiling moves.
    pub fn earn_budget_credit(&mut self) {
        if self.budget_credit < BUDGET_CREDIT_MAX {
            self.budget_credit += 1;
        }
    }
}

/// The most budget credits ONE task can earn, from any combination of
/// gate-infrastructure failures and interruptions. Two is the deliberate
/// ceiling: it covers "the host broke, got fixed, broke again" without making
/// an endlessly broken host unfinishable-but-never-looping.
pub const BUDGET_CREDIT_MAX: u8 = 2;

/// How many orchestrator-exit interruptions of ONE task earn a budget credit.
/// The same ceiling as [`BUDGET_CREDIT_MAX`], counted separately so a task
/// that was both interrupted twice AND hit two broken gates still has a
/// bounded (not unbounded) worst case.
pub const INTERRUPTION_CREDIT_MAX: u8 = 2;

impl Default for TaskStatus {
    fn default() -> Self {
        TaskStatus {
            state: TaskState::Ready,
            attempts: 0,
            last_error: None,
            phase: None,
            attempt_started_ts: None,
            attempt_worker: None,
            dispatched_attempt: None,
            hint: None,
            hint_budget: None,
            cascade_top: false,
            base_branch: None,
            budget_credit: 0,
            interruptions: 0,
        }
    }
}

/// One attempt's phase in the effect sandwich (pi-durable journal):
/// commit intent → perform effect → commit outcome. Persisted at every
/// boundary so a crashed orchestrator can resume an attempt without
/// re-running the expensive, non-replayable agent step.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum AttemptPhase {
    /// Worktree created; the agent may be running but nothing durable
    /// proves it finished. Resume must re-run the agent (safe).
    #[default]
    Spawned,
    /// The agent exited 0 and its change is committed on the attempt
    /// branch. Never re-invoke the agent after this point.
    AgentDone,
    /// The acceptance gate passed. Only the (idempotent) merge remains.
    GatePassed,
    /// The attempt exhausted the turn cap and was judged continuation-
    /// eligible; a fresh continuation attempt is being prepared. Nothing
    /// durable proves the continuation ran, so a crash resumes as a fresh
    /// agent attempt (spec: lifecycle/turn-cap-continuation-attempt).
    TurnCapContinuation,
    /// The attempt's merge hit a conflict and the one-shot auto-retry
    /// (rebase → gate re-run → re-merge, spec: worktree/merge-conflict-
    /// auto-retry) is in flight. A crash inside it resumes at the gate on
    /// the rebased branch — the agent is never re-invoked.
    MergeRetry,
    /// The gate passed but the merge was refused for a NON-conflict reason
    /// (dirty target, moved checkout, untracked collision, hook refusal —
    /// spec: worktree/a-blocked-merge-parks-the-attempt). The attempt is
    /// PARKED: branch + worktree stay under their own names, no receipt is
    /// written, no attempt is spent, and ONLY the merge is retried (never
    /// the agent, never the gate) until it lands or the run stops. The
    /// payload carries everything the eventual `merged` receipt needs
    /// (worker, model, spend, wall clock, provenance — [`ParkedMerge`])
    /// plus the block reason and the retry's due time, so the park state
    /// and the phase journal in ONE atomic save. Boxed: the phase rides in
    /// every `TaskStatus`, and the other variants are unit-sized.
    MergeBlocked(Box<ParkedMerge>),
}

/// How a stale `running` attempt resumes after a crash, derived from its
/// journaled [`AttemptPhase`] (startup heal in `run.rs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeAction {
    /// No durable agent outcome → fresh attempt (agent, gate, merge).
    RerunAgent,
    /// Agent outcome is committed → re-run only the acceptance gate, merge.
    RerunGate,
    /// Gate already passed → re-run only the merge, idempotently.
    MergeOnly,
}

/// Map a journaled phase to the resume plan. `None` (legacy state files,
/// inter-attempt gap) and `Spawned` both mean "the agent's outcome was
/// never committed" → the always-safe `RerunAgent`.
pub fn resume_action(phase: Option<AttemptPhase>) -> ResumeAction {
    match phase {
        None | Some(AttemptPhase::Spawned) | Some(AttemptPhase::TurnCapContinuation) => {
            ResumeAction::RerunAgent
        }
        Some(AttemptPhase::AgentDone) => ResumeAction::RerunGate,
        Some(AttemptPhase::GatePassed) => ResumeAction::MergeOnly,
        // A conflict retry may already have rebased the branch; re-running
        // the gate on it (then merging) is always safe and never re-invokes
        // the agent. RerunGate over MergeOnly because the spec REQUIRES the
        // gate to be re-run after a rebase.
        Some(AttemptPhase::MergeRetry) => ResumeAction::RerunGate,
        // A parked attempt (spec: worktree/a-blocked-merge-parks-the-attempt)
        // resumes exactly like `gate_passed`: merge only — never the agent,
        // never the gate. A still-blocked merge re-parks.
        Some(AttemptPhase::MergeBlocked(_)) => ResumeAction::MergeOnly,
    }
}

/// Outcome recorded on a receipt. Pre-routing receipts (only ever written
/// on success) deserialize as "merged".
fn default_outcome() -> String {
    "merged".to_string()
}

/// A single per-contract verdict from an optional `accept_report.json`.
/// Stored as a Vec (not a HashMap) to preserve file/key ordering.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ContractVerdict {
    pub contract: String,
    pub verdict: String,
}

/// Proof of the exact acceptance-gate run recorded on a receipt
/// (`Receipt::gate`). `exit_code` is the gate process's status — `None`
/// when it was killed by the timeout and never exited. `sha256` is the
/// lowercase-hex SHA-256 of the gate's combined stdout and stderr — the
/// byte stream whose tail a failed receipt's `error` carries — and `bytes`
/// is the length of that stream, so the proof names the gate's output
/// exactly without storing it verbatim.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GateProof {
    pub exit_code: Option<i32>,
    pub sha256: String,
    pub bytes: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Receipt {
    pub task: String,
    pub attempt: u32,
    pub worker: String,
    pub model: String,
    pub wall_clock_s: f64,
    pub tokens: Option<u64>,
    /// Harness turn count for this attempt. `None` for legacy receipts and
    /// for non-agent bookkeeping receipts (recovered/interrupted/verified).
    #[serde(default)]
    pub turns: Option<u32>,
    /// Prompt-side and completion-side token counts for this attempt
    /// (accumulated `usage.prompt_tokens` / `usage.completion_tokens`).
    /// Total stays in `tokens`; the split lets cost estimation drop the
    /// 3:1 blend guess once measured ratios exist. `None` when the
    /// provider does not report a split (and on legacy receipts).
    #[serde(default)]
    pub prompt_tokens: Option<u64>,
    #[serde(default)]
    pub completion_tokens: Option<u64>,
    pub ts: u64,
    #[serde(default = "default_outcome")]
    pub outcome: String,
    /// Failure reason for the receipt. For gate failures (`acceptance gate
    /// failed (exit N): …`) this is the TAIL of the gate's combined output
    /// (last ≤200 chars, on line boundaries) so retry prompts show why the
    /// gate rejected the work, not the banner's first line; for every other
    /// failure it is the first line of the reason (≤200 chars). `None` on
    /// merged/verified attempts and for legacy receipts.
    #[serde(default)]
    pub error: Option<String>,
    /// The provider's OWN reported cost for this attempt, in MICRO-USD
    /// (integer, so the ledger carries no float drift). `None` means the
    /// provider reported no cost — which is NOT zero: every provider tested
    /// here reports exactly 0, indistinguishable from "not tracked", so a
    /// reported 0 is recorded as `None`, never as a measured free run.
    #[serde(default)]
    pub cost_micros: Option<u64>,
    /// Per-contract verdicts from an optional `accept_report.json`
    /// (verify AND merged tasks). `None` when no report was present/parseable.
    #[serde(default)]
    pub contracts: Option<Vec<ContractVerdict>>,
    /// Failure class when the attempt FAILED: `"infra"` (a harness,
    /// transport, or environment problem — provider error, timeout, stall,
    /// missing binary, git/io error, harness budget wall — that is NOT a
    /// verdict on this worker's reliability) or `"agent"` (the agent's work
    /// itself was wrong: non-zero exit, gate failure, scope violation, no
    /// change). `None` for non-failed receipts (merged/verified),
    /// `interrupted`/`recovered` bookkeeping receipts, and legacy receipts.
    /// Trust statistics SHALL exclude `"infra"` receipts from the numerator
    /// AND the denominator ([`Receipt::counts_as_verdict`]) — the worker did
    /// not fail, the infrastructure did. An infra failure still counts
    /// toward the task's `attempts` / `max_attempts` retry budget (an
    /// attempt genuinely happened) and toward cost totals (the tokens were
    /// spent); only the trust statistic ignores it.
    #[serde(default)]
    pub failure_class: Option<String>,
    /// Receipt schema version: `1` for every receipt written from
    /// 2026-12-12-evidence-export on. The serde default `0` means the key
    /// was absent — a receipt written before provenance existed — so legacy
    /// files load unchanged as version `0`.
    #[serde(default)]
    pub receipt_version: u32,
    /// The running af's own version string, exactly as `af --version` prints
    /// it, so a receipt attributes the attempt to the orchestrator build
    /// that ran it. `None` on legacy receipts.
    #[serde(default)]
    pub af_version: Option<String>,
    /// The merge-target commit the attempt branch was cut from: the merge
    /// base of the attempt branch and the merge target, taken BEFORE the
    /// attempt is merged. `None` when no attempt branch exists when the
    /// receipt is written (and on legacy receipts).
    #[serde(default)]
    pub base_commit: Option<String>,
    /// The commit on the merge target that brought the attempt's work in:
    /// the commit `worktree::merge` creates. Set on `merged` receipts and on
    /// `recovered` bookkeeping receipts (which record their own merge);
    /// `None` on `failed`, `verified` and `interrupted` receipts.
    #[serde(default)]
    pub commit: Option<String>,
    /// Proof of the exact acceptance-gate run for this attempt:
    /// [`GateProof`]. `None` when no gate ran for the attempt (and on
    /// legacy receipts).
    #[serde(default)]
    pub gate: Option<GateProof>,
}

/// Outcome recorded for an attempt lost because the orchestrator itself died
/// mid-attempt: no agent result, no gate result, and an unknown duration.
pub const OUTCOME_INTERRUPTED: &str = "interrupted";

/// Outcome recorded when `af recover` or `af run`'s pre-dispatch reuse merges
/// an archived rejected branch. This is a BOOKKEEPING marker, not a new
/// attempt: no agent ran (the marker's `wall_clock_s` is 0.0) and it names the
/// archived attempt it reclaims so `af cost` can pair it with the failed
/// receipt whose work was merged.
pub const OUTCOME_RECOVERED: &str = "recovered";

impl Receipt {
    /// Does this outcome count as a verdict on the WORKER's reliability?
    ///
    /// `merged`, `failed`, and `verified` are verdicts. [`OUTCOME_INTERRUPTED`] is
    /// excluded because the attempt was lost when the orchestrator itself
    /// died (no agent result, no gate result); [`OUTCOME_RECOVERED`] is
    /// excluded because no agent ran at all — recovery re-validates and
    /// merges work that was already paid for. A `failed` attempt whose
    /// [`failure_class`](Self::failure_class) is `"infra"` is also excluded:
    /// the infrastructure (provider, transport, harness, git/io) failed, not
    /// the worker, so it must never lower the worker's trust. Every trust
    /// statistic must exclude all of these from the numerator AND the
    /// denominator.
    pub fn counts_as_verdict(&self) -> bool {
        (self.outcome == "merged" || self.outcome == "failed" || self.outcome == "verified")
            && self.failure_class.as_deref() != Some("infra")
    }

    /// Whether this receipt represents a successful outcome (a verdict).
    ///
    /// `merged` and `verified` are both successes (they are verdicts);
    /// `failed` is not.
    pub fn is_success(&self) -> bool {
        self.outcome == "merged" || self.outcome == "verified"
    }
}

/// The persistence interface every agentflow backend must provide.
///
/// A `StateStore` owns one directory and is responsible for two things:
/// atomic status persistence (a torn write must never corrupt the readable
/// state) and append-only receipts (no two receipts may overwrite one
/// another). The generic conformance suite in `tests/conformance.rs`
/// encodes those guarantees so every backend is held to the same contract.
pub trait StateStore {
    fn status_file(&self) -> PathBuf;
    fn load(&self) -> HashMap<String, TaskStatus>;
    fn save(&self, m: &HashMap<String, TaskStatus>) -> io::Result<()>;
    fn append_receipt(&self, r: &Receipt) -> io::Result<()>;
    fn load_receipts(&self) -> Vec<Receipt>;
}

#[derive(Debug)]
pub struct Store {
    pub dir: PathBuf,
    /// Debounce baseline (B.3 / dogfood-r1 hot spot #1): the map this
    /// process last persisted to `run-state.json`. SHARED across every
    /// clone of the Store (the loop thread and the attempt threads save
    /// through clones), so [`Store::save_if_changed`] can skip a no-op
    /// rewrite without the baseline ever diverging from what is on disk.
    /// `None` until the first save — the first save always writes.
    baseline: Arc<Mutex<Option<HashMap<String, TaskStatus>>>>,
}

impl Clone for Store {
    /// Clones SHARE the debounce baseline: a save through any clone keeps
    /// the one baseline every `save_if_changed` compares against.
    fn clone(&self) -> Self {
        Store {
            dir: self.dir.clone(),
            baseline: Arc::clone(&self.baseline),
        }
    }
}

/// Chronological sort key for a receipt file name: `(ts, name)` where the
/// sub-second nanos segment of the name (`<task>-<attempt>-<ts>-<nanos>x.json`)
/// is zero-padded first, so `50000000` sorts before `123456789` the way the
/// numbers do. Older names were written without padding; names without a
/// nanos segment (legacy `A-1-0.json`) sort unchanged as plain text — and
/// because `-` (0x2D) sorts before `.` (0x2E), a legacy name sorts AFTER a
/// padded name sharing its task/attempt/ts prefix, not before it
/// (dogfood-r1 A.3: the old comment claimed the opposite).
fn receipt_order(ts: u64, name: &str) -> (u64, String) {
    let normalized = match name
        .strip_suffix("x.json")
        .and_then(|stem| stem.rsplit('-').next())
    {
        Some(nanos) if !nanos.is_empty() && nanos.bytes().all(|b| b.is_ascii_digit()) => {
            let n: u64 = nanos.parse().unwrap_or(0);
            let prefix = &name[..name.len() - "x.json".len() - nanos.len()];
            format!("{prefix}{n:09}x.json")
        }
        _ => name.to_string(),
    };
    (ts, normalized)
}

impl Store {
    pub fn new(dir: PathBuf) -> Store {
        Store {
            dir,
            baseline: Arc::new(Mutex::new(None)),
        }
    }

    /// The shared debounce baseline, tolerating a poisoned lock (the value
    /// it guards is an optimization hint, never correctness-bearing).
    fn baseline_lock(&self) -> MutexGuard<'_, Option<HashMap<String, TaskStatus>>> {
        self.baseline.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn status_file(&self) -> PathBuf {
        self.dir.join("run-state.json")
    }

    /// Read the status map for read-only display paths.
    ///
    /// LOUD on corruption: a state file that exists but cannot be parsed is
    /// reported to stderr (naming the file) and only then treated as empty —
    /// it is never silently presented as a fresh campaign. Any path that
    /// would ACT on the result must use [`Store::load_checked`] instead.
    pub fn load(&self) -> HashMap<String, TaskStatus> {
        match self.load_checked() {
            Ok(m) => m,
            Err(e) => {
                eprintln!(
                    "warning: {e}; showing an empty campaign (the unreadable file was left in place)"
                );
                HashMap::new()
            }
        }
    }

    /// Fallible read of the status map.
    ///
    /// * `Ok(empty)` when the state file does not exist — a fresh campaign is
    ///   legitimate, not an error;
    /// * `Err` (naming the path and the parse problem) when the file exists
    ///   but cannot be read or is not a task map — the file is never
    ///   modified or overwritten, it is evidence;
    /// * `Ok(map)` otherwise.
    pub fn load_checked(&self) -> io::Result<HashMap<String, TaskStatus>> {
        let path = self.status_file();
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(HashMap::new()),
            Err(e) => {
                return Err(io::Error::new(
                    e.kind(),
                    format!("read state file {}: {e}", path.display()),
                ));
            }
        };
        serde_json::from_str::<HashMap<String, TaskStatus>>(&raw).map_err(|e| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("parse state file {}: {e}", path.display()),
            )
        })
    }

    /// Atomically persist `m` to `run-state.json`.
    ///
    /// Each call writes its own temp file, fsyncs it, then renames it over
    /// the final path. Concurrent callers never share or truncate one
    /// another's temp file, and the rename is the single atomic install step.
    /// The temp file is removed if the write or the rename fails.
    ///
    /// A successful save also records `m` as the SHARED debounce baseline
    /// (see [`Store::save_if_changed`]), so every write through any clone
    /// keeps that baseline equal to the installed file.
    pub fn save(&self, m: &HashMap<String, TaskStatus>) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let data = serde_json::to_vec_pretty(m).map_err(io::Error::other)?;
        atomic_write(&self.dir, "run-state.json", &data)?;
        *self.baseline_lock() = Some(m.clone());
        Ok(())
    }

    /// Debounced save (B.3 / dogfood-r1 hot spot #1): the dispatch loop's
    /// per-tick bookkeeping must not rewrite the WHOLE map — pretty-serialize
    /// O(#tasks) + temp file + fsync + rename — when nothing changed since
    /// the last persisted map. This method writes ONLY when `m` differs from
    /// the baseline this process last persisted (through any clone of this
    /// Store); an unchanged map is a pure in-memory comparison, no I/O.
    ///
    /// The crash-safety contract (ADR-3, arc42 ch. 6.2) is untouched: every
    /// ACTUAL write still goes through [`Store::save`]'s unique temp file +
    /// fsync + atomic rename, so a partially-written state file can never
    /// pass for a good one. Skipping a write is only ever a skip of a write
    /// that would have installed bytes identical to what is already there.
    pub fn save_if_changed(&self, m: &HashMap<String, TaskStatus>) -> io::Result<()> {
        {
            let baseline = self.baseline_lock();
            if baseline.as_ref() == Some(m) {
                return Ok(());
            }
        }
        self.save(m)
    }

    /// The heartbeat sidecar (spec: state/interrupted-attempts-carry-a-
    /// heartbeat-bounded-duration): `<state_dir>/heartbeats.json`, a plain
    /// `{task id: unix ts}` map written through the SAME atomic write as
    /// `run-state.json`. It lives BESIDE the run-state map — never inside
    /// it — so a legacy `run-state.json` deserializes byte-identically and
    /// no reader of the task map ever sees an unfamiliar key.
    pub fn heartbeat_file(&self) -> PathBuf {
        self.dir.join("heartbeats.json")
    }

    /// The liveness ledger: task id → the unix ts of the LAST poll tick
    /// that saw that task's attempt still in flight.
    ///
    /// A heartbeat is a bounded-duration HINT, never a ledger of record:
    /// a missing file is a fresh campaign (empty map), and a file that
    /// exists but cannot be parsed is reported (naming the file, like
    /// every other read path) and then treated as empty — losing the
    /// hints only degrades an interrupted report back to today's wording,
    /// it can never corrupt a campaign.
    pub fn load_heartbeats(&self) -> HashMap<String, i64> {
        let path = self.heartbeat_file();
        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return HashMap::new(),
            Err(e) => {
                eprintln!(
                    "warning: read heartbeat file {}: {e}; treating it as empty (the file was left in place)",
                    path.display()
                );
                return HashMap::new();
            }
        };
        serde_json::from_str::<HashMap<String, i64>>(&raw).unwrap_or_else(|e| {
            eprintln!(
                "warning: parse heartbeat file {}: {e}; treating it as empty (the file was left in place)",
                path.display()
            );
            HashMap::new()
        })
    }

    /// Stamp `ts` as the last liveness proof for every task in `tasks`
    /// (load-modify-save through the atomic write, so a concurrent
    /// attempt-thread write is never torn and a losing stamp is superseded
    /// whole by the next tick). An empty `tasks` is a no-op: no read, no
    /// write. A stamp that is ALREADY on disk (every task's stored stamp
    /// equals `ts` — e.g. two ticks of the same wall-clock second) is
    /// batched: no rewrite, no fsync (B.3, the per-tick heartbeat stamp is
    /// the main per-tick mutation; batch it).
    pub fn stamp_heartbeats(&self, tasks: &[String], ts: i64) -> io::Result<()> {
        if tasks.is_empty() {
            return Ok(());
        }
        let mut map = self.load_heartbeats();
        let mut changed = false;
        for t in tasks {
            if map.get(t) != Some(&ts) {
                map.insert(t.clone(), ts);
                changed = true;
            }
        }
        if !changed {
            return Ok(());
        }
        self.save_heartbeats(&map)
    }

    /// Forget the stamp of every task in `tasks`. Dispatch does this: a
    /// FRESH attempt starts WITHOUT a heartbeat (the first reap tick
    /// stamps it), so a stamp left by a previous attempt can never bound
    /// the new one — an attempt that dies before its first tick keeps the
    /// legacy unbounded wording instead of a misleadingly small bounded
    /// one. Clearing a task that was never stamped is a no-op.
    pub fn clear_heartbeats(&self, tasks: &[String]) -> io::Result<()> {
        if tasks.is_empty() {
            return Ok(());
        }
        let mut map = self.load_heartbeats();
        if tasks.iter().all(|t| !map.contains_key(t)) {
            return Ok(());
        }
        for t in tasks {
            map.remove(t);
        }
        self.save_heartbeats(&map)
    }

    fn save_heartbeats(&self, map: &HashMap<String, i64>) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let data = serde_json::to_vec_pretty(map).map_err(io::Error::other)?;
        atomic_write(&self.dir, "heartbeats.json", &data)
    }

    pub fn log_dir(&self) -> PathBuf {
        self.dir.join("logs")
    }

    pub fn prompt_dir(&self) -> PathBuf {
        self.dir.join("prompts")
    }

    pub fn receipt_dir(&self) -> PathBuf {
        self.dir.join("receipts")
    }

    pub fn append_receipt(&self, r: &Receipt) -> io::Result<()> {
        std::fs::create_dir_all(self.receipt_dir())?;
        let data = serde_json::to_vec_pretty(r).map_err(io::Error::other)?;
        // Nanos in the name: fast retries can land in the same second
        // (task-attempt-ts would otherwise overwrite, losing receipts). The
        // `.json` suffix marks a COMPLETE receipt; `atomic_write` installs it
        // through a non-`.json` temp file while the bytes are in flight.
        // Nanos zero-padded (9 digits) so the name sorts chronologically
        // even as a plain string (see `receipt_order`).
        let name = format!(
            "{}-{}-{}-{:09}x.json",
            r.task,
            r.attempt,
            r.ts,
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0)
        );
        atomic_write(&self.receipt_dir(), &name, &data)
    }

    /// All receipts across runs (sorted by timestamp), for `af cost`.
    ///
    /// Read-only path: unreadable `.json` receipts are dropped from the
    /// displayed history. Use [`Store::load_receipts_checked`] to see them.
    pub fn load_receipts(&self) -> Vec<Receipt> {
        self.load_receipts_checked().0
    }

    /// Read every `.json` receipt, returning the valid receipts (sorted by
    /// `ts`, then file name with the nanos compared numerically) and one
    /// human-readable message per unreadable `.json` file.
    ///
    /// Only `.json` files are considered at all: an interrupted atomic write
    /// leaves `<final-name>.tmp-<pid>-<counter>`, which is structurally
    /// incapable of being counted as a phantom receipt. A corrupt receipt is
    /// history, not a fatal error — it is reported by name, never allowed to
    /// block a campaign.
    pub fn load_receipts_checked(&self) -> (Vec<Receipt>, Vec<String>) {
        let mut out: Vec<(String, Receipt)> = Vec::new();
        let mut problems = Vec::new();
        let dir = self.receipt_dir();
        match std::fs::read_dir(&dir) {
            Ok(rd) => {
                for e in rd.flatten() {
                    let path = e.path();
                    // A leftover temp file (`<name>.json.tmp-...`) is not `.json`
                    // and can never be mistaken for a completed receipt.
                    if path.extension().and_then(|s| s.to_str()) != Some("json") {
                        continue;
                    }
                    let name = e.file_name().to_string_lossy().into_owned();
                    match std::fs::read_to_string(&path) {
                        Ok(s) => match serde_json::from_str::<Receipt>(&s) {
                            Ok(r) => out.push((name.clone(), r)),
                            Err(err) => problems.push(format!("unreadable receipt {name}: {err}")),
                        },
                        Err(err) => problems.push(format!("unreadable receipt {name}: {err}")),
                    }
                }
            }
            // A receipts dir that does not exist is a fresh campaign —
            // legitimately empty. A dir that EXISTS but cannot be read
            // (a plain file sits on the path, EACCES, ENOTDIR) is the same
            // class as an unreadable state file: report it by name, never
            // silently present a paid-for history as "no receipts"
            // (dogfood-r1 A.3: the report-never-empty contract extended to
            // the receipt directory itself).
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => problems.push(format!(
                "cannot read receipt directory {}: {e}",
                dir.display()
            )),
        }
        // Deterministic order on every platform: ts first, then the file
        // name (`read_dir` order is unspecified; equal-ts receipts from one
        // campaign must not shuffle between OSes). `AF-1-0.json` before
        // `AF-1-1.json` everywhere; the sub-second nanos compare NUMERICALLY
        // (`receipt_order`), since `af cost` "latest", `af status --json`
        // verdicts and the director journal all read `last()`.
        out.sort_by_key(|(name, r)| receipt_order(r.ts, name));
        (out.into_iter().map(|(_, r)| r).collect(), problems)
    }

    pub fn lock_file(&self) -> PathBuf {
        self.dir.join(".lock")
    }

    /// Acquire the single-writer lock for this state dir.
    ///
    /// Unlinks `run-state.json` from concurrent `af run` processes: creates
    /// `<state_dir>/.lock` with O_CREAT|O_EXCL and records this pid. A second
    /// live owner gets an error; a lock whose pid is dead is reclaimed.
    pub fn acquire_lock(&self) -> io::Result<LockGuard> {
        std::fs::create_dir_all(&self.dir)?;
        let path = self.lock_file();
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                writeln!(f, "{}", std::process::id())?;
                Ok(LockGuard {
                    state_dir: self.dir.clone(),
                })
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                let existing = std::fs::read_to_string(&path).unwrap_or_default();
                let pid: u32 = existing.trim().parse().unwrap_or(0);
                if pid != 0 && pid_alive(pid) {
                    Err(io::Error::other(format!(
                        "another af owns this state dir (pid {pid})"
                    )))
                } else {
                    // Stale lock: the owner is gone. Reclaim it.
                    std::fs::write(&path, format!("{}\n", std::process::id()))?;
                    Ok(LockGuard {
                        state_dir: self.dir.clone(),
                    })
                }
            }
            Err(e) => Err(e),
        }
    }
}

/// Incremental receipts (B.3 / dogfood-r1 hot spot #2): the dispatch
/// loop polls the receipts ledger every tick, but receipts are
/// APPEND-ONLY — a receipt file is written once (atomically, by
/// `append_receipt`) and never rewritten. A [`ReceiptIndex`] therefore
/// reads and parses each receipt file AT MOST ONCE:
/// [`Store::refresh_receipts`] directory-scans (cheap), parses only the
/// not-yet-seen `.json` files, and keeps the same sorted view
/// [`Store::load_receipts`] would return.
#[derive(Debug, Default)]
pub struct ReceiptIndex {
    entries: Vec<(String, Receipt)>,
    problems: Vec<String>,
    seen: HashSet<String>,
}

impl ReceiptIndex {
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of valid receipts indexed (same order as `load_receipts`).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// True when no valid receipt is indexed.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The valid receipts, sorted exactly as `load_receipts` returns
    /// them (ts, then the file name with the nanos compared
    /// numerically — `last()` is the newest receipt).
    pub fn receipts(&self) -> Vec<Receipt> {
        self.entries.iter().map(|(_, r)| r.clone()).collect()
    }

    /// One human-readable message per unreadable `.json` receipt (the
    /// same wording [`Store::load_receipts_checked`] reports), reported
    /// once per file, never re-reported on later refreshes.
    pub fn problems(&self) -> &[String] {
        &self.problems
    }
}

impl Store {
    /// Refresh `idx` from the receipts directory: read and parse ONLY
    /// the `.json` files the index has not seen. Returns true when the
    /// index GREW (a new receipt file appeared) — the loop's signal to
    /// recompute its derived caches — and false on a quiet poll (no
    /// receipt parsed). Missing directory: a fresh campaign, no
    /// change. A directory that exists but cannot be read is reported
    /// through `idx.problems()` exactly like `load_receipts_checked`,
    /// never silently empty.
    pub fn refresh_receipts(&self, idx: &mut ReceiptIndex) -> bool {
        let dir = self.receipt_dir();
        let rd = match std::fs::read_dir(&dir) {
            Ok(rd) => rd,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return false,
            Err(e) => {
                let msg = format!("cannot read receipt directory {}: {e}", dir.display());
                if !idx.problems.contains(&msg) {
                    idx.problems.push(msg);
                }
                return false;
            }
        };
        let mut grew = false;
        for e in rd.flatten() {
            let path = e.path();
            // A leftover temp file (`<name>.json.tmp-...`) is not
            // `.json` and can never be mistaken for a completed
            // receipt (same rule as `load_receipts_checked`).
            if path.extension().and_then(|s| s.to_str()) != Some("json") {
                continue;
            }
            let name = e.file_name().to_string_lossy().into_owned();
            if idx.seen.contains(&name) {
                continue;
            }
            // A file is read (and its problem reported) AT MOST ONCE:
            // receipts are append-only, so a re-scan of a known name
            // costs only the directory entry.
            idx.seen.insert(name.clone());
            grew = true;
            match std::fs::read_to_string(&path) {
                Ok(s) => match serde_json::from_str::<Receipt>(&s) {
                    Ok(r) => idx.entries.push((name, r)),
                    Err(err) => idx
                        .problems
                        .push(format!("unreadable receipt {name}: {err}")),
                },
                Err(err) => idx
                    .problems
                    .push(format!("unreadable receipt {name}: {err}")),
            }
        }
        if grew {
            // Same deterministic order as `load_receipts_checked`.
            idx.entries
                .sort_by_key(|(name, r)| receipt_order(r.ts, name));
        }
        grew
    }
}

impl StateStore for Store {
    fn status_file(&self) -> PathBuf {
        Store::status_file(self)
    }

    fn load(&self) -> HashMap<String, TaskStatus> {
        Store::load(self)
    }

    fn save(&self, m: &HashMap<String, TaskStatus>) -> io::Result<()> {
        Store::save(self, m)
    }

    fn append_receipt(&self, r: &Receipt) -> io::Result<()> {
        Store::append_receipt(self, r)
    }

    fn load_receipts(&self) -> Vec<Receipt> {
        Store::load_receipts(self)
    }
}

/// Held for the lifetime of a run; releasing it removes `<state_dir>/.lock`.
#[derive(Debug)]
pub struct LockGuard {
    state_dir: PathBuf,
}

impl LockGuard {
    pub fn state_dir(&self) -> &PathBuf {
        &self.state_dir
    }
}

impl Drop for LockGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(self.state_dir.join(".lock"));
    }
}

/// Liveness check with no extra dependency: `kill -0 <pid>` succeeds only
/// while the process exists (and we may signal it).
fn pid_alive(pid: u32) -> bool {
    std::process::Command::new("sh")
        .args(["-c", &format!("kill -0 {pid}")])
        // The probe is expected to fail for stale pids; don't spam stderr.
        .stderr(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Process-global sequence: distinguishes every temp path this process ever
/// creates, so concurrent writers (threads) never share one.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Atomically install `data` at `<dir>/<name>`.
///
/// Writes a UNIQUE temp file in the SAME directory (so the final rename is
/// atomic), fsyncs it, then renames it over the final path. The temp name is
/// deliberately NOT `*.json` — it is `<name>.tmp-<pid>-<counter>` — so an
/// interrupted write can never be mistaken for a receipt. The temp file is
/// removed if the write or the rename fails.
pub(crate) fn atomic_write(dir: &Path, name: &str, data: &[u8]) -> io::Result<()> {
    let final_path = dir.join(name);
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!("{name}.tmp-{}-{seq}", std::process::id()));
    let installed = std::fs::File::create(&tmp)
        .and_then(|mut f| {
            // fsync before rename: a power loss cannot install a truncated
            // or empty document.
            f.write_all(data)?;
            f.sync_all()
        })
        .and_then(|_| std::fs::rename(&tmp, &final_path));
    if installed.is_err() {
        // Never leak a partial temp file for the next process to guess at.
        let _ = std::fs::remove_file(&tmp);
    }
    installed
}

pub fn now_ts() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Liveness of the orchestrator the pid file names (spec:
/// state/stale-run-reconciliation). `af.pid` is written by `af run` at
/// startup as bare pid text and removed on any normal exit; a `kill -9`
/// leaves it behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrchestratorProbe {
    /// `af.pid` names a process that still exists → the previous run is
    /// LIVE and reconciles nothing.
    Alive(i32),
    /// `af.pid` names a process that no longer exists → the previous run is
    /// dead and its `running` tasks must be reconciled.
    Dead(i32),
    /// No readable `af.pid` (absent, unreadable, or garbage content) →
    /// today's behavior: startup self-heal only, no status warning.
    Absent,
}

/// Read `<state_dir>/af.pid` and probe whether the named orchestrator is
/// still alive. Liveness is the same `kill -0` check `af run`'s state-dir
/// lock uses (reused [`pid_alive`]). A missing/unreadable/non-numeric pid
/// file yields [`OrchestratorProbe::Absent`].
pub fn probe_orchestrator(state_dir: &Path) -> OrchestratorProbe {
    let pid = std::fs::read_to_string(state_dir.join("af.pid"))
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok());
    match pid {
        Some(p) if pid_alive(p) => OrchestratorProbe::Alive(p as i32),
        Some(p) => OrchestratorProbe::Dead(p as i32),
        None => OrchestratorProbe::Absent,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ops::Deref;

    /// RAII guard for a scratch directory under std::env::temp_dir()
    /// (agentflow#10): the directory is removed when the guard drops — on
    /// success OR panic — so test runs never leak `af-*` scratch dirs that
    /// exhaust the build host's tmpfs inodes. Derefs to `PathBuf` so the
    /// returned guard transparently plays the role the old `PathBuf` did.
    pub struct TmpDirGuard {
        path: PathBuf,
    }

    impl TmpDirGuard {
        fn new(path: PathBuf) -> Self {
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            TmpDirGuard { path }
        }
    }

    impl Deref for TmpDirGuard {
        type Target = PathBuf;
        fn deref(&self) -> &PathBuf {
            &self.path
        }
    }

    impl AsRef<Path> for TmpDirGuard {
        fn as_ref(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TmpDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn tmpdir() -> TmpDirGuard {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("af-state-{}-{n}", std::process::id()));
        TmpDirGuard::new(d)
    }

    #[test]
    fn probe_orchestrator_classifies_dead_live_absent_and_garbage_pid_files() {
        // Dead: a pid that cannot exist on any real host.
        let dir = tmpdir();
        std::fs::write(dir.join("af.pid"), format!("{}\n", i32::MAX)).unwrap();
        assert_eq!(
            probe_orchestrator(&dir),
            OrchestratorProbe::Dead(i32::MAX),
            "a non-existent pid is a dead orchestrator"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // Live: this test process's own pid exists.
        let dir = tmpdir();
        std::fs::write(dir.join("af.pid"), format!("{}\n", std::process::id())).unwrap();
        assert_eq!(
            probe_orchestrator(&dir),
            OrchestratorProbe::Alive(std::process::id() as i32),
            "our own pid is a live orchestrator"
        );
        let _ = std::fs::remove_dir_all(&dir);

        // Absent: no pid file at all → today's behavior.
        let dir = tmpdir();
        assert_eq!(probe_orchestrator(&dir), OrchestratorProbe::Absent);
        let _ = std::fs::remove_dir_all(&dir);

        // Absent: garbage content (not a number) → today's behavior.
        let dir = tmpdir();
        std::fs::write(dir.join("af.pid"), "not-a-pid\n").unwrap();
        assert_eq!(probe_orchestrator(&dir), OrchestratorProbe::Absent);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn base_branch_persists_in_the_run_state_entry() {
        // spec: worktree/merge-target-is-pinned-per-attempt#the-pin-survives-a-restart
        let dir = tmpdir();
        let store = Store::new(dir.clone());
        // A legacy state file (no `base_branch` key) deserializes as `None`
        // — the pre-pin behavior, never an error.
        std::fs::write(
            store.dir.join("run-state.json"),
            r#"{ "A": { "state": "running", "attempts": 1 } }"#,
        )
        .unwrap();
        let legacy = store.load();
        assert_eq!(legacy["A"].base_branch, None, "legacy entry unpinned");
        // The dispatching thread records the base branch in the SAME entry;
        // a restart (a fresh Store over the same dir) reads it back.
        let mut m = legacy;
        m.entry("A".to_string()).or_default().base_branch = Some("main".to_string());
        store.save(&m).unwrap();
        let reloaded = Store::new(dir.clone()).load();
        assert_eq!(
            reloaded["A"].base_branch.as_deref(),
            Some("main"),
            "the recorded base survives the restart"
        );
        // A re-dispatch overwrites the previous attempt's base.
        let mut m2 = reloaded;
        m2.entry("A".to_string()).or_default().base_branch = Some("release/1".to_string());
        store.save(&m2).unwrap();
        assert_eq!(
            Store::new(dir.clone()).load()["A"].base_branch.as_deref(),
            Some("release/1")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn torn_write_never_corrupts() {
        let dir = tmpdir();
        let store = Store::new(dir.clone());
        let mut m = HashMap::new();
        m.insert(
            "A".to_string(),
            TaskStatus {
                budget_credit: 0,
                interruptions: 0,
                state: TaskState::Done,
                attempts: 1,
                last_error: None,
                phase: None,
                attempt_started_ts: None,
                attempt_worker: None,
                dispatched_attempt: None,
                hint: None,
                hint_budget: None,
                cascade_top: false,

                base_branch: None,
            },
        );
        store.save(&m).unwrap();
        // Simulate an interrupted write: a temp file left behind (no rename to final).
        std::fs::write(
            dir.join("run-state.json.tmp12345"),
            r#"{ "A": { "state": "running", "#,
        )
        .unwrap();
        let loaded = store.load();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded["A"].state, TaskState::Done);
        // Stale temp files never override the real state file.
        assert!(std::fs::read_to_string(store.status_file())
            .unwrap()
            .contains("done"));
    }

    #[test]
    fn resume_action_maps_every_phase_to_a_resume_plan() {
        assert_eq!(resume_action(None), ResumeAction::RerunAgent);
        assert_eq!(
            resume_action(Some(AttemptPhase::Spawned)),
            ResumeAction::RerunAgent,
            "Spawned means no durable agent outcome — safe re-run"
        );
        assert_eq!(
            resume_action(Some(AttemptPhase::AgentDone)),
            ResumeAction::RerunGate
        );
        assert_eq!(
            resume_action(Some(AttemptPhase::GatePassed)),
            ResumeAction::MergeOnly
        );
        // A continuation is prepared but has produced no durable outcome —
        // a crash in that window resumes as a fresh agent attempt.
        assert_eq!(
            resume_action(Some(AttemptPhase::TurnCapContinuation)),
            ResumeAction::RerunAgent
        );
    }

    // spec: lifecycle/turn-cap-continuation-attempt
    #[test]
    fn turn_cap_continuation_phase_persists_snake_case() {
        let dir = tmpdir();
        let store = Store::new(dir.clone());
        let mut m = HashMap::new();
        m.insert(
            "A".to_string(),
            TaskStatus {
                budget_credit: 0,
                interruptions: 0,
                state: TaskState::Ready,
                attempts: 1,
                last_error: Some("harness: turn cap 16 reached".into()),
                phase: Some(AttemptPhase::TurnCapContinuation),
                attempt_started_ts: None,
                attempt_worker: Some("w1".into()),
                dispatched_attempt: None,
                hint: None,
                hint_budget: None,
                cascade_top: false,

                base_branch: None,
            },
        );
        store.save(&m).unwrap();
        let raw = std::fs::read_to_string(store.status_file()).unwrap();
        assert!(
            raw.contains("\"turn_cap_continuation\""),
            "phase must serialize as snake_case: {raw}"
        );
        assert_eq!(
            store.load()["A"].phase,
            Some(AttemptPhase::TurnCapContinuation)
        );
        assert_eq!(
            resume_action(store.load()["A"].phase.clone()),
            ResumeAction::RerunAgent
        );
        // Merge-conflict auto-retry (spec: worktree/merge-conflict-auto-
        // retry): a crash inside the retry resumes at the gate on the
        // rebased branch — the agent is never re-invoked.
        assert_eq!(
            resume_action(Some(AttemptPhase::MergeRetry)),
            ResumeAction::RerunGate
        );
        // A parked attempt (spec: worktree/a-blocked-merge-parks-the-attempt)
        // resumes merge-only — never the agent, never the gate.
        assert_eq!(
            resume_action(Some(AttemptPhase::MergeBlocked(Box::default()))),
            ResumeAction::MergeOnly
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn phase_persists_snake_case_and_legacy_files_load_without_it() {
        let dir = tmpdir();
        let store = Store::new(dir.clone());
        let mut m = HashMap::new();
        m.insert(
            "A".to_string(),
            TaskStatus {
                budget_credit: 0,
                interruptions: 0,
                state: TaskState::Running,
                attempts: 1,
                last_error: None,
                phase: Some(AttemptPhase::AgentDone),
                attempt_started_ts: None,
                attempt_worker: None,
                dispatched_attempt: None,
                hint: None,
                hint_budget: None,
                cascade_top: false,

                base_branch: None,
            },
        );
        store.save(&m).unwrap();
        let raw = std::fs::read_to_string(store.status_file()).unwrap();
        assert!(
            raw.contains("\"agent_done\""),
            "phase must serialize as snake_case: {raw}"
        );
        assert_eq!(store.load()["A"].phase, Some(AttemptPhase::AgentDone));

        // The merge-retry phase (spec: worktree/merge-conflict-auto-retry)
        // serializes to the exact `merge_retry` string the spec's receipt
        // contract names.
        let mut m = HashMap::new();
        m.insert(
            "B".to_string(),
            TaskStatus {
                budget_credit: 0,
                interruptions: 0,
                state: TaskState::Running,
                attempts: 1,
                last_error: None,
                phase: Some(AttemptPhase::MergeRetry),
                attempt_started_ts: None,
                attempt_worker: None,
                dispatched_attempt: None,
                hint: None,
                hint_budget: None,
                cascade_top: false,

                base_branch: None,
            },
        );
        store.save(&m).unwrap();
        let raw = std::fs::read_to_string(store.status_file()).unwrap();
        assert!(
            raw.contains("\"merge_retry\""),
            "merge_retry phase must serialize as snake_case: {raw}"
        );
        assert_eq!(store.load()["B"].phase, Some(AttemptPhase::MergeRetry));

        // Legacy state file (written before the journal existed) has no
        // `phase` key — it must still load, as None (= RerunAgent).
        std::fs::write(
            store.status_file(),
            r#"{ "A": { "state": "running", "attempts": 1, "last_error": null } }"#,
        )
        .unwrap();
        let s = &store.load()["A"];
        assert_eq!(s.state, TaskState::Running);
        assert_eq!(s.phase, None, "missing phase key defaults to None");
        assert_eq!(resume_action(s.phase.clone()), ResumeAction::RerunAgent);
    }

    /// The parked-merge state (spec: worktree/a-blocked-merge-parks-the-
    /// attempt) round-trips the run-state entry exactly: the phase carries
    /// the park payload (spend + provenance + reason + due time), so the
    /// eventual `merged` receipt is complete after a restart. Legacy entries
    /// (and every other phase) are untouched.
    #[test]
    fn parked_merge_state_round_trips_and_legacy_files_load_without_it() {
        let dir = tmpdir();
        let store = Store::new(dir.clone());
        let mut m = HashMap::new();
        m.insert(
            "A".to_string(),
            TaskStatus {
                budget_credit: 0,
                interruptions: 0,
                state: TaskState::Running,
                attempts: 1,
                last_error: Some("waiting: merge blocked (dirty)".into()),
                phase: Some(AttemptPhase::MergeBlocked(Box::new(ParkedMerge {
                    worker: "w1".into(),
                    model: "gpt-4o".into(),
                    tokens: Some(1234),
                    turns: Some(3),
                    prompt_tokens: Some(900),
                    completion_tokens: Some(334),
                    cost_micros: Some(4_200),
                    wall_clock_s: 12.5,
                    base_commit: Some("abc".into()),
                    gate: Some(GateProof {
                        exit_code: Some(0),
                        sha256: "deadbeef".into(),
                        bytes: 7,
                    }),
                    contracts: None,
                    reason: "merge target is dirty (notes.txt)".into(),
                    due_ts: 42,
                }))),
                attempt_started_ts: None,
                attempt_worker: None,
                dispatched_attempt: None,
                hint: None,
                hint_budget: None,
                cascade_top: false,
                base_branch: Some("main".into()),
            },
        );
        store.save(&m).unwrap();
        let raw = std::fs::read_to_string(store.status_file()).unwrap();
        assert!(
            raw.contains("\"merge_blocked\""),
            "parked phase must serialize snake_case: {raw}"
        );
        let s = &store.load()["A"];
        assert_eq!(resume_action(s.phase.clone()), ResumeAction::MergeOnly);
        let Some(AttemptPhase::MergeBlocked(p)) = &s.phase else {
            panic!("phase must be MergeBlocked, got {:?}", s.phase);
        };
        assert_eq!(p.worker, "w1");
        assert_eq!(p.model, "gpt-4o");
        assert_eq!(p.tokens, Some(1234));
        assert_eq!(p.turns, Some(3));
        assert_eq!(p.cost_micros, Some(4_200));
        assert_eq!(p.wall_clock_s, 12.5);
        assert_eq!(p.base_commit.as_deref(), Some("abc"));
        assert_eq!(p.gate.as_ref().map(|g| g.bytes), Some(7));
        assert_eq!(p.reason, "merge target is dirty (notes.txt)");
        assert_eq!(p.due_ts, 42);

        // A state file written before the park existed — phase `merge_blocked`
        // without any spend — is a LEGACY shape only hand-written files could
        // produce (af always journals the payload with the phase); it still
        // fails loudly rather than silently losing the park state.
        std::fs::write(
            store.status_file(),
            r#"{ "A": { "state": "running", "attempts": 1, "phase": "merge_blocked" } }"#,
        )
        .unwrap();
        assert!(
            store.load_checked().is_err(),
            "a bare merge_blocked string is not a valid journal entry"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_receipt_without_outcome_is_merged() {
        let d = tmpdir();
        let body = r#"{"task":"A","attempt":1,"worker":"w1","model":"m","wall_clock_s":1.0,"tokens":null,"ts":0}"#;
        let dir = d.join("receipts");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("A-1-0.json"), body).unwrap();
        let rs = Store::new(d.clone()).load_receipts();
        assert_eq!(rs.len(), 1);
        assert_eq!(
            rs[0].outcome, "merged",
            "pre-routing receipts were success-only"
        );
        assert_eq!(rs[0].cost_micros, None, "legacy receipts predate the field");
        // A receipt that DOES carry a measured cost round-trips it exactly —
        // the integer micro-USD survives the JSON boundary unchanged.
        std::fs::write(
            dir.join("A-1-1.json"),
            r#"{"task":"A","attempt":1,"worker":"w1","model":"m","wall_clock_s":1.0,"tokens":null,"ts":0,"cost_micros":12300}"#,
        )
        .unwrap();
        let rs = Store::new(d.clone()).load_receipts();
        // Deterministic order (ts, then file name): the legacy receipt
        // (A-1-0) first, the costed one (A-1-1) second — on every OS.
        assert_eq!(rs.len(), 2);
        assert_eq!(rs[0].cost_micros, None);
        assert_eq!(rs[1].cost_micros, Some(12_300));
    }

    /// Same-second receipts are ordered by the sub-second nanos in their
    /// file names — NUMERICALLY. The nanos are not zero-padded on disk
    /// (`T-1-100-50000000x.json` vs `T-1-100-123456789x.json`), so a plain
    /// string compare of the names would put 123 456 789 before 50 000 000
    /// and shuffle the ledger: `af cost` "latest", `af status --json`
    /// verdicts and the director journal all read `last()`.
    #[test]
    fn same_second_receipts_order_by_numeric_nanos() {
        let d = tmpdir();
        let dir = d.join("receipts");
        std::fs::create_dir_all(&dir).unwrap();
        let body = |outcome: &str| {
            format!(
                r#"{{"task":"T","attempt":1,"worker":"w1","model":"m","wall_clock_s":1.0,"tokens":null,"ts":100,"outcome":"{outcome}"}}"#
            )
        };
        // Written in this order: small nanos first (older), big nanos second.
        std::fs::write(dir.join("T-1-100-50000000x.json"), body("first")).unwrap();
        std::fs::write(dir.join("T-1-100-123456789x.json"), body("second")).unwrap();
        // A padded name (new writers) and a legacy name without nanos sort
        // in the same scheme: legacy first, then nanos ascending.
        std::fs::write(dir.join("T-1-100-000000007x.json"), body("third")).unwrap();
        std::fs::write(dir.join("T-1-100-legacy"), "not json").ok();
        let rs = Store::new(d.clone()).load_receipts();
        let outcomes: Vec<&str> = rs.iter().map(|r| r.outcome.as_str()).collect();
        assert_eq!(
            outcomes,
            ["third", "first", "second"],
            "7 < 50 000 000 < 123 456 789 nanos"
        );
    }

    #[test]
    fn receipts_append_and_aggregate() {
        let _guard = tmpdir();
        let store = Store::new(_guard.clone());
        store
            .append_receipt(&Receipt {
                task: "A".into(),
                attempt: 1,
                worker: "w1".into(),
                model: "m".into(),
                wall_clock_s: 12.5,
                tokens: Some(100),
                turns: None,
                prompt_tokens: None,
                completion_tokens: None,
                ts: 1,
                outcome: "merged".into(),
                error: None,
                cost_micros: None,
                contracts: None,
                failure_class: None,
                receipt_version: 1,
                af_version: None,
                base_commit: None,
                commit: None,
                gate: None,
            })
            .unwrap();
        store
            .append_receipt(&Receipt {
                task: "B".into(),
                attempt: 1,
                worker: "w2".into(),
                model: "m".into(),
                wall_clock_s: 7.0,
                tokens: None,
                turns: None,
                prompt_tokens: None,
                completion_tokens: None,
                ts: 2,
                outcome: "failed".into(),
                error: Some("agent exited 7".into()),
                cost_micros: None,
                contracts: None,
                failure_class: None,
                receipt_version: 1,
                af_version: None,
                base_commit: None,
                commit: None,
                gate: None,
            })
            .unwrap();
        let rs = store.load_receipts();
        assert_eq!(rs.len(), 2);
        assert_eq!(rs[0].task, "A");
        assert_eq!(rs[0].wall_clock_s, 12.5);
        let total: f64 = rs.iter().map(|r| r.wall_clock_s).sum();
        assert!((total - 19.5).abs() < 1e-9);
    }

    #[test]
    fn verified_counts_as_a_verdict() {
        let r = Receipt {
            task: "A".into(),
            attempt: 1,
            worker: "w1".into(),
            model: "m".into(),
            wall_clock_s: 1.0,
            tokens: None,
            turns: None,
            prompt_tokens: None,
            completion_tokens: None,
            ts: 0,
            outcome: "verified".into(),
            error: None,
            cost_micros: None,
            contracts: None,
            failure_class: None,
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
        };
        assert!(r.counts_as_verdict(), "verified must count as a verdict");
    }

    #[test]
    fn is_success_treats_merged_and_verified_as_successes() {
        for outcome in ["merged", "verified"] {
            let r = Receipt {
                task: "A".into(),
                attempt: 1,
                worker: "w1".into(),
                model: "m".into(),
                wall_clock_s: 1.0,
                tokens: None,
                turns: None,
                prompt_tokens: None,
                completion_tokens: None,
                ts: 0,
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
            };
            assert!(r.is_success(), "{outcome} must count as a success");
        }
        let failed = Receipt {
            task: "A".into(),
            attempt: 1,
            worker: "w1".into(),
            model: "m".into(),
            wall_clock_s: 1.0,
            tokens: None,
            turns: None,
            prompt_tokens: None,
            completion_tokens: None,
            ts: 0,
            outcome: "failed".into(),
            error: Some("boom".into()),
            cost_micros: None,
            contracts: None,
            failure_class: None,
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
        };
        assert!(!failed.is_success(), "failed must NOT count as a success");
    }

    #[test]
    fn contract_verdict_round_trips() {
        let cv = ContractVerdict {
            contract: "C-M1".into(),
            verdict: "pass".into(),
        };
        let s = serde_json::to_string(&cv).unwrap();
        assert_eq!(s, r#"{"contract":"C-M1","verdict":"pass"}"#);
        let back: ContractVerdict = serde_json::from_str(&s).unwrap();
        assert_eq!(back, cv);
    }

    #[test]
    // spec: state/failure-class-on-receipts#infra-failures-are-not-trust-verdicts
    fn infra_failed_receipt_is_not_a_verdict() {
        for cls in ["infra", "agent"] {
            let mut r = Receipt {
                task: "A".into(),
                attempt: 1,
                worker: "w1".into(),
                model: "m".into(),
                wall_clock_s: 1.0,
                tokens: None,
                turns: None,
                prompt_tokens: None,
                completion_tokens: None,
                ts: 0,
                outcome: "failed".into(),
                error: Some("x".into()),
                cost_micros: None,
                contracts: None,
                failure_class: Some(cls.into()),
                receipt_version: 1,
                af_version: None,
                base_commit: None,
                commit: None,
                gate: None,
            };
            if cls == "infra" {
                assert!(
                    !r.counts_as_verdict(),
                    "an infra failure is NOT a verdict on the worker"
                );
            } else {
                assert!(
                    r.counts_as_verdict(),
                    "an agent failure IS a verdict on the worker"
                );
            }
            // A merged receipt never has a failure class; nothing breaks.
            r.outcome = "merged".into();
            r.failure_class = None;
            assert!(r.counts_as_verdict());
        }
    }

    #[test]
    // spec: state/failure-class-on-receipts#legacy-failed-receipts-stay-verdicts
    fn legacy_failed_receipt_without_failure_class_is_a_verdict() {
        let r = Receipt {
            task: "A".into(),
            attempt: 1,
            worker: "w1".into(),
            model: "m".into(),
            wall_clock_s: 1.0,
            tokens: None,
            turns: None,
            prompt_tokens: None,
            completion_tokens: None,
            ts: 0,
            outcome: "failed".into(),
            error: Some("agent exited NonZero (code 7)".into()),
            cost_micros: None,
            contracts: None,
            failure_class: None,
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
        };
        // Backward compatible: a pre-failure-class receipt deserializes with
        // failure_class None and still counts as a verdict (today's behavior).
        assert!(r.counts_as_verdict());
    }

    // spec: state/interrupted-attempts-carry-a-heartbeat-bounded-duration
    #[test]
    fn heartbeat_sidecar_round_trips_stamps_and_clears_them() {
        let dir = tmpdir();
        let store = Store::new(dir.clone());

        // A fresh campaign has NO heartbeats: missing file = empty map,
        // and an empty stamp list writes nothing at all.
        assert!(store.load_heartbeats().is_empty());
        store.stamp_heartbeats(&[], 100).unwrap();
        store.clear_heartbeats(&[]).unwrap();
        assert!(
            !store.heartbeat_file().exists(),
            "empty task lists never create the sidecar"
        );

        // Stamps persist through the atomic write and survive a reload.
        store
            .stamp_heartbeats(&["A".to_string(), "B".to_string()], 100)
            .unwrap();
        let map = store.load_heartbeats();
        assert_eq!(map.get("A"), Some(&100));
        assert_eq!(map.get("B"), Some(&100));

        // A later tick moves ONE stamp forward without dropping the other.
        store.stamp_heartbeats(&["A".to_string()], 200).unwrap();
        let map = store.load_heartbeats();
        assert_eq!(map.get("A"), Some(&200), "the tick refreshes the stamp");
        assert_eq!(map.get("B"), Some(&100), "the other stamp is kept");

        // Clearing forgets exactly the named tasks; clearing a task that
        // was never stamped changes nothing.
        store.clear_heartbeats(&["B".to_string()]).unwrap();
        let map = store.load_heartbeats();
        assert_eq!(map.get("B"), None);
        assert_eq!(map.get("A"), Some(&200));
        store.clear_heartbeats(&["NEVER".to_string()]).unwrap();
        assert_eq!(store.load_heartbeats().get("A"), Some(&200));

        // The sidecar lives BESIDE run-state.json: the task map is never
        // touched by a heartbeat write, and a legacy run-state file still
        // deserializes byte-identically (no unfamiliar key inside it).
        let mut status = HashMap::new();
        status.insert(
            "A".to_string(),
            TaskStatus {
                state: TaskState::Running,
                attempts: 1,
                attempt_started_ts: Some(50),
                ..Default::default()
            },
        );
        store.save(&status).unwrap();
        store.stamp_heartbeats(&["A".to_string()], 300).unwrap();
        let raw = std::fs::read_to_string(store.status_file()).unwrap();
        assert!(
            !raw.contains("heartbeat"),
            "the run-state map carries no heartbeat key: {raw}"
        );
        let reloaded = store.load();
        assert_eq!(reloaded["A"].attempt_started_ts, Some(50));
        assert_eq!(store.load_heartbeats().get("A"), Some(&300));

        // A corrupt sidecar is reported and then treated as empty — it can
        // never corrupt a campaign, it only degrades the report.
        std::fs::write(store.heartbeat_file(), "{ not json").unwrap();
        assert!(store.load_heartbeats().is_empty());
        // A sidecar that cannot even be READ (a directory where the file
        // belongs) degrades the same way.
        std::fs::remove_file(store.heartbeat_file()).unwrap();
        std::fs::create_dir(store.heartbeat_file()).unwrap();
        assert!(store.load_heartbeats().is_empty());
        std::fs::remove_dir(store.heartbeat_file()).unwrap();
        // ...and the next stamp REPLACES the corrupt file (atomic write).
        store.stamp_heartbeats(&["A".to_string()], 400).unwrap();
        assert_eq!(store.load_heartbeats().get("A"), Some(&400));

        let _ = std::fs::remove_dir_all(&*dir);
    }

    /// dogfood-r1 A.3 pin: the report-never-empty contract applies to the
    /// receipts DIRECTORY itself. A missing dir is a fresh campaign
    /// (legitimately empty, no problem reported); a dir that exists but
    /// cannot be read (here: a plain file sits on the path) must be
    /// reported by name — never silently presented as "no receipts".
    #[test]
    fn unreadable_receipt_dir_is_reported_never_silently_empty() {
        let d = tmpdir();
        let store = Store::new(d.clone());

        // No receipts dir at all → legitimately empty, nothing reported.
        let (rs, problems) = store.load_receipts_checked();
        assert!(rs.is_empty(), "fresh campaign has no receipts");
        assert!(
            problems.is_empty(),
            "a missing receipts dir is not a problem: {problems:?}"
        );

        // The receipts path occupied by a PLAIN FILE: read_dir fails
        // (ENOTDIR) — a paid-for history must never be shown as empty.
        std::fs::write(d.join("receipts"), "not a directory").unwrap();
        let (rs, problems) = store.load_receipts_checked();
        assert!(rs.is_empty());
        assert_eq!(
            problems.len(),
            1,
            "the unreadable receipts dir is reported by name: {problems:?}"
        );
        assert!(
            problems[0].contains("receipts"),
            "the problem names the directory: {}",
            problems[0]
        );
    }

    /// dogfood-r1 A.3 MEASUREMENT (not a regression pin — dg-improve-perf
    /// owns the pin): the atomic save path at synthetic scale. 1,000
    /// TaskStatus entries, 10 saves best-of, on the host's disk-backed
    /// TMPDIR. Prints the number (stderr + a persistent log line the
    /// operator can fetch after a gate run) and only asserts CORRECTNESS:
    /// a full synthetic map round-trips through save/load untouched.
    #[test]
    fn measure_save_scale() {
        const TASKS: usize = 1_000;
        const ITERS: u32 = 10;
        let dir = tmpdir();
        let mut m: HashMap<String, TaskStatus> = HashMap::with_capacity(TASKS);
        for i in 0..TASKS {
            m.insert(
                format!("TASK-{i:04}"),
                TaskStatus {
                    state: TaskState::Running,
                    attempts: (i % 3) as u32,
                    last_error: Some(format!("synthetic error {i}")),
                    ..Default::default()
                },
            );
        }
        let store = Store::new(dir.clone());
        store.save(&m).expect("first synthetic save");
        let mut best_us = u128::MAX;
        for _ in 0..ITERS {
            let t = std::time::Instant::now();
            store.save(&m).expect("synthetic save");
            best_us = best_us.min(t.elapsed().as_micros());
        }
        let bytes = std::fs::metadata(store.status_file())
            .map(|md| md.len())
            .unwrap_or(0);
        let line = format!(
            "measure_save_scale: {TASKS} TaskStatus entries, {bytes} bytes of pretty JSON, \
             best of {ITERS} atomic saves = {best_us} µs (save = to_vec_pretty + tmp write + \
             fsync + rename)"
        );
        eprintln!("{line}");
        // Persist next to the scratch tree (the gate host's TMPDIR) so the
        // number survives the run and can be fetched with one ssh.
        let _ = std::fs::write(
            std::env::temp_dir().join("af-dg-audit-state-measure.log"),
            format!("{line}\n"),
        );
        // Correctness only — NEVER a timing assertion.
        let reloaded = Store::new(dir.clone()).load();
        assert_eq!(reloaded.len(), TASKS, "every synthetic task survives");
        assert_eq!(
            reloaded["TASK-0042"].last_error.as_deref(),
            Some("synthetic error 42")
        );
        assert_eq!(reloaded["TASK-0999"].state, TaskState::Running);
    }

    // --- B.3 (dg-improve-perf): debounced whole-map saves + incremental
    // --- receipts. Unit pins for the two hot-spot fixes; the synthetic-scale
    // --- regression pin lives in tests/perf.rs::synthetic_state_scale.

    fn scratch_receipt(task: &str, attempt: u32, ts: u64) -> Receipt {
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
            ts,
            outcome: "merged".into(),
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

    #[test]
    fn save_if_changed_skips_an_unchanged_map_and_writes_a_changed_one() {
        let dir = TmpDirGuard::new(
            std::env::temp_dir().join(format!("af-perf-debounce-{}", std::process::id())),
        );
        let store = Store::new(dir.clone());
        let m1: HashMap<String, TaskStatus> = [("A".to_string(), TaskStatus::default())]
            .into_iter()
            .collect();
        let m2: HashMap<String, TaskStatus> = [(
            "A".to_string(),
            TaskStatus {
                attempts: 3,
                ..Default::default()
            },
        )]
        .into_iter()
        .collect();

        // The FIRST save always writes (no baseline yet).
        store.save(&m1).unwrap();
        assert!(dir.join("run-state.json").exists());

        // An unchanged map is a pure skip: delete the file to PROVE the
        // skip performed no I/O, then re-save the same map — still absent.
        std::fs::remove_file(dir.join("run-state.json")).unwrap();
        store.save_if_changed(&m1).unwrap();
        assert!(
            !dir.join("run-state.json").exists(),
            "an unchanged map must skip the write entirely"
        );

        // A changed map still lands atomically on disk (crash-safety
        // contract untouched) and becomes the new baseline.
        store.save_if_changed(&m2).unwrap();
        let on_disk = store.load_checked().unwrap();
        assert_eq!(on_disk["A"].attempts, 3);

        // The baseline is SHARED across clones (attempt threads save
        // through clones): a skip decided through one clone sees the
        // baseline every other clone persisted.
        let clone = store.clone();
        std::fs::remove_file(dir.join("run-state.json")).unwrap();
        clone.save_if_changed(&m2).unwrap();
        assert!(
            !dir.join("run-state.json").exists(),
            "clones share the debounce baseline"
        );
        // A save through a clone updates the shared baseline for everyone.
        store.save(&m1).unwrap();
        std::fs::remove_file(dir.join("run-state.json")).unwrap();
        clone.save_if_changed(&m1).unwrap();
        assert!(
            !dir.join("run-state.json").exists(),
            "a save through any clone keeps the one baseline honest"
        );
    }

    #[test]
    fn stamp_heartbeats_batches_a_same_ts_restamp() {
        let dir = TmpDirGuard::new(
            std::env::temp_dir().join(format!("af-perf-heartbeat-{}", std::process::id())),
        );
        let store = Store::new(dir.clone());
        let tasks = ["T".to_string(), "U".to_string()];
        store.stamp_heartbeats(&tasks, 100).unwrap();
        assert_eq!(store.load_heartbeats()["T"], 100);
        // A restamp of the SAME ts while the sidecar is intact (two ticks
        // of one wall-clock second) is batched: the stored stamps already
        // equal the tick's, so no rewrite happens — the bytes on disk are
        // untouched.
        let before = std::fs::read(dir.join("heartbeats.json")).unwrap();
        store.stamp_heartbeats(&tasks, 100).unwrap();
        assert_eq!(
            std::fs::read(dir.join("heartbeats.json")).unwrap(),
            before,
            "a same-ts restamp is batched, never rewritten"
        );
        // If the sidecar was LOST, the same stamp is re-persisted
        // (self-healing): the loaded map was empty, so the stamp differs.
        std::fs::remove_file(dir.join("heartbeats.json")).unwrap();
        store.stamp_heartbeats(&tasks, 100).unwrap();
        assert_eq!(store.load_heartbeats()["U"], 100);
        // A FORWARD stamp always rewrites (monotonic liveness).
        store.stamp_heartbeats(&tasks, 200).unwrap();
        assert_eq!(store.load_heartbeats()["T"], 200);
        let _ = std::fs::remove_dir_all(dir.as_path());
    }

    #[test]
    fn refresh_receipts_parses_each_file_at_most_once() {
        let dir = TmpDirGuard::new(
            std::env::temp_dir().join(format!("af-perf-receipts-{}", std::process::id())),
        );
        let store = Store::new(dir.clone());
        let mut idx = ReceiptIndex::new();

        // A missing receipts dir is a fresh campaign: no change, no problem.
        assert!(!store.refresh_receipts(&mut idx));
        assert!(idx.is_empty());
        assert!(idx.problems().is_empty());

        // Append-only: the first refresh parses everything and reports the
        // growth; later quiet polls parse NOTHING (a corrupt file's problem
        // is reported once, never re-reported).
        store.append_receipt(&scratch_receipt("A", 1, 10)).unwrap();
        store.append_receipt(&scratch_receipt("B", 1, 20)).unwrap();
        std::fs::write(dir.join("receipts").join("broken-x.json"), b"{not json").unwrap();
        assert!(store.refresh_receipts(&mut idx), "new files grow the index");
        assert_eq!(idx.len(), 2);
        let rs = idx.receipts();
        assert_eq!(rs[0].task, "A", "same sorted order as load_receipts");
        assert_eq!(rs[1].task, "B");
        assert_eq!(idx.problems().len(), 1, "the corrupt file is reported");
        for _ in 0..3 {
            assert!(
                !store.refresh_receipts(&mut idx),
                "a quiet poll changes nothing"
            );
        }
        assert_eq!(idx.problems().len(), 1, "reported once, never re-reported");
        assert_eq!(idx.len(), store.load_receipts().len());

        // A receipts dir that exists but cannot be read is reported by
        // name, never silently empty (the A.3 report-never-empty contract).
        let dir2 = TmpDirGuard::new(
            std::env::temp_dir().join(format!("af-perf-receipts2-{}", std::process::id())),
        );
        std::fs::write(dir2.join("receipts"), b"i am a file").unwrap();
        let store2 = Store::new(dir2.clone());
        let mut idx2 = ReceiptIndex::new();
        assert!(!store2.refresh_receipts(&mut idx2));
        assert_eq!(idx2.problems().len(), 1);
        assert!(idx2.problems()[0].contains("cannot read receipt directory"));
    }
}
