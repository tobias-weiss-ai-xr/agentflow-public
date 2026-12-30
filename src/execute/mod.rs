//! Execute: one task attempt — worktree → prompt → agent → gate → merge
//! (spec: lifecycle). Retries & status transitions are decided by the run
//! loop (`run::loop`); this module performs a single attempt and reports the
//! outcome.
//!
//! Split (SI-EXEC-SPLIT): `env` (agent env/home), `gate` (failure classes +
//! gate tails), `task` (`execute_task` + receipt bookkeeping), `attempt`
//! (the pipeline), `preserve` (cleanup/keep), `worktree` (materialize/seed),
//! `scope` (changed paths + violations) and `prompt` (render + consult).

use crate::config::{Config, Settings};
use crate::state::{GateProof, Store};

mod attempt;
mod env;

// Typed errors (task dg-improve-errors, Phase B slice 2): the
// dependency-free error enum lives in `src/error.rs` and is registered
// here with an explicit `#[path]` — the SAME pattern `src/run/mod.rs`
// uses for `execute/runmod_testing.rs` — because this slice may not edit
// `src/lib.rs`. Reachable as `agentflow::execute::error`; FOLLOW-UP:
// hoist to a top-level `pub mod error;` in `lib.rs` once the scope allows
// it (the file location never changes, only the declaration).
#[path = "../error.rs"]
pub mod error;

mod gate;
mod preserve;
mod prompt;
mod scope;
mod task;
#[cfg(test)]
mod testing;
mod worktree;

// Re-exports: the public `execute` API and the crate-internal surface are
// unchanged by the module split (SI-EXEC-SPLIT, pure move).
pub use self::env::{agent_env, agent_home, remove_agent_home};
pub use self::gate::{
    classify_failure, gate_infra_failure, gate_infra_failure_or_none, last_output_line,
    FailureClass,
};
pub use self::prompt::{render_prompt, render_prompt_with_kept_work};
pub use self::task::execute_task;
pub use self::worktree::{seed_from_archives, Seed};

pub(crate) use self::gate::tail_of_gate_output; // run::reuse
pub(crate) use self::prompt::consult_cli; // decision, director
pub(crate) use self::scope::{changed_paths, scope_violations}; // run::reuse, run::recover, harness
pub(crate) use self::task::REUSE_DECLINE_PREFIX; // run::reuse
pub(crate) use self::worktree::attempt_branch_is_durable; // run::loop

#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    Merged,
    Verified,
    Failed(String),
    /// The gate passed but the merge was refused for a NON-conflict reason
    /// (spec: worktree/a-blocked-merge-parks-the-attempt): the attempt is
    /// PARKED, not judged — no receipt, no attempt spent, branch + worktree
    /// kept — and the loop retries ONLY the merge. The payload is the merge
    /// error (git's own message where there is one).
    MergeBlocked(String),
}

/// Provenance of ONE attempt, captured where each event happens inside
/// `execute_attempt` and attached to the attempt's receipt by `execute_task`
/// (spec: state/receipt-provenance). Every field starts `None`: the receipt
/// stays honest about what never happened (no attempt branch, no gate run,
/// no merge).
#[derive(Default)]
struct AttemptProvenance {
    /// The merge-target commit the attempt branch was cut from (merge base,
    /// taken before the merge).
    base_commit: Option<String>,
    /// Proof of the acceptance-gate run, when a gate ran at all.
    gate: Option<GateProof>,
    /// The merge commit `worktree::merge` created — merged attempts only.
    commit: Option<String>,
}

#[derive(Clone)]
pub struct ExecCtx {
    pub cfg: Config,
    pub st: Settings,
    pub store: Store,
    pub merge_locks: crate::worktree::MergeLocks,
    /// One gate verdict per (task, commit) per run (spec:
    /// lifecycle/a-gate-verdict-is-remembered-per-commit-for-the-run). The
    /// pre-dispatch reuse path RECORDS what the gate answered; this attempt
    /// path CONSULTS before it gates, so a commit already judged this run is
    /// not judged twice.
    pub gate_verdicts: crate::run::gate_verdicts::GateVerdictsRef,
}

#[cfg(test)]
mod split_integrity {
    //! SI-EXEC-SPLIT split integrity (pure-move guard): the split modules
    //! exist on disk and every stratum stays reachable through the `execute`
    //! root, so call sites inside and outside the crate keep compiling.

    use super::*;
    use std::path::Path;

    #[test]
    fn every_split_module_exists_on_disk() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("execute");
        for file in [
            "mod.rs",
            "env.rs",
            "gate.rs",
            "task.rs",
            "attempt.rs",
            "preserve.rs",
            "worktree.rs",
            "scope.rs",
            "prompt.rs",
            "testing.rs",
        ] {
            assert!(dir.join(file).is_file(), "src/execute/{file} is missing");
        }
    }

    #[test]
    fn the_split_strata_stay_reachable_through_the_execute_root() {
        // Pure functions of the split, called through the re-exports.
        assert_eq!(super::gate::outcome_name(&Outcome::Merged), "merged");
        assert_eq!(
            tail_of_gate_output(""),
            "",
            "empty gate output -> empty tail"
        );
        assert!(scope_violations(&[], &[]).is_empty());
        // Compile-linked wiring: the re-exported surface keeps its types.
        let _: fn(&str) -> &'static str = classify_failure;
        let _: fn(&str) -> bool = gate_infra_failure_or_none;
        let _: fn(&str) -> String = tail_of_gate_output;
        let _: fn(&[String], &[String]) -> Vec<String> = scope_violations;
        let _ = super::prompt::render_prompt;
        let _ = super::env::agent_env;
        let _ = super::worktree::seed_from_archives;
        let _ = super::task::execute_task;
    }
}
