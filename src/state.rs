//! State: atomic JSON persistence of task status + cost receipts.
//!
//! Writes go to a unique temp file (per-process id + a process-global atomic
//! sequence), are fsync'd, then atomically renamed over `run-state.json` — so
//! even several attempt threads saving at once can never corrupt the readable
//! state. A state file that exists but does not parse is reported, never
//! silently treated as an empty campaign (ADR-3, ch. 6.2 of arc42).

use crate::config::TaskState;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::OpenOptions;
use std::io;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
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
}

impl TaskStatus {
    /// Attempts this task may spend in total: the configured `max_attempts`
    /// plus any director-granted `hint_budget`. Every "exhausted?" check
    /// (scheduler readiness, reap, startup heal) goes through here so a
    /// re-armed task is dispatched and judged consistently everywhere.
    pub fn attempt_ceiling(&self, max_attempts: u32) -> u32 {
        max_attempts.saturating_add(self.hint_budget.unwrap_or(0))
    }
}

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
        }
    }
}

/// One attempt's phase in the effect sandwich (pi-durable journal):
/// commit intent → perform effect → commit outcome. Persisted at every
/// boundary so a crashed orchestrator can resume an attempt without
/// re-running the expensive, non-replayable agent step.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Default)]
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

#[derive(Debug, Clone)]
pub struct Store {
    pub dir: PathBuf,
}

/// Chronological sort key for a receipt file name: `(ts, name)` where the
/// sub-second nanos segment of the name (`<task>-<attempt>-<ts>-<nanos>x.json`)
/// is zero-padded first, so `50000000` sorts before `123456789` the way the
/// numbers do. Older names were written without padding; names without a
/// nanos segment (legacy `A-1-0.json`) sort unchanged, i.e. before padded
/// ones by their plain text.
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
        Store { dir }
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
    pub fn save(&self, m: &HashMap<String, TaskStatus>) -> io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let data = serde_json::to_vec_pretty(m).map_err(io::Error::other)?;
        atomic_write(&self.dir, "run-state.json", &data)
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
        if let Ok(rd) = std::fs::read_dir(self.receipt_dir()) {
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

    fn tmpdir() -> PathBuf {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let d = std::env::temp_dir().join(format!("af-state-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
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
    fn torn_write_never_corrupts() {
        let dir = tmpdir();
        let store = Store::new(dir.clone());
        let mut m = HashMap::new();
        m.insert(
            "A".to_string(),
            TaskStatus {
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
            resume_action(store.load()["A"].phase),
            ResumeAction::RerunAgent
        );
        // Merge-conflict auto-retry (spec: worktree/merge-conflict-auto-
        // retry): a crash inside the retry resumes at the gate on the
        // rebased branch — the agent is never re-invoked.
        assert_eq!(
            resume_action(Some(AttemptPhase::MergeRetry)),
            ResumeAction::RerunGate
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
        assert_eq!(resume_action(s.phase), ResumeAction::RerunAgent);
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
        let rs = Store::new(d).load_receipts();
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
        let rs = Store::new(d).load_receipts();
        let outcomes: Vec<&str> = rs.iter().map(|r| r.outcome.as_str()).collect();
        assert_eq!(
            outcomes,
            ["third", "first", "second"],
            "7 < 50 000 000 < 123 456 789 nanos"
        );
    }

    #[test]
    fn receipts_append_and_aggregate() {
        let store = Store::new(tmpdir());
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
        };
        // Backward compatible: a pre-failure-class receipt deserializes with
        // failure_class None and still counts as a verdict (today's behavior).
        assert!(r.counts_as_verdict());
    }
}
