//! Agent-child environment: the env allowlist (ADR-10) and the
//! per-attempt scratch home (spec: sandbox, lifecycle/agent-homes).

use crate::config::{Settings, Worker};

/// System env keys the agent child needs to function (PATH, temp dirs, OS
/// loader bits). Everything else in the orchestrator env is withheld.
const AGENT_ENV_BASE: &[&str] = &[
    "PATH",
    "HOME",
    "USERPROFILE",
    "TEMP",
    "TMP",
    "SYSTEMROOT",
    "WINDIR",
    "COMSPEC",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMFILES",
    // Commit identity for the agent's own git commits (standard git env).
    "GIT_AUTHOR_NAME",
    "GIT_AUTHOR_EMAIL",
    "GIT_COMMITTER_NAME",
    "GIT_COMMITTER_EMAIL",
    // llvm-cov (coverage-gate.sh) sets this so the instrumented test process
    // writes its .profraw to the coverage output dir. It must reach the agent
    // child too: an instrumented stub that loses it falls back to writing
    // `default_*.profraw` into its current directory — the WORKTREE — which
    // becomes an uncommitted edit the orchestrator (correctly) commits and the
    // scope check rightly flags. Inheritance (the `%p` per-pid pattern) keeps
    // coverage out of the worktree without concurrent-writer collisions.
    "LLVM_PROFILE_FILE",
];

/// Sandbox policy for the agent child (ADR-10): env allowlist that exposes
/// ONLY this worker's `api_key_env` (+ optional passthrough), plus git
/// hygiene pairs (no credential prompts/helpers). `lookup` abstracts env
/// access for testing.
pub fn agent_env(
    worker: &Worker,
    lookup: &dyn Fn(&str) -> Option<String>,
) -> (Vec<(&'static str, &'static str)>, Vec<String>) {
    let mut allow: Vec<String> = AGENT_ENV_BASE.iter().map(|&s| s.to_string()).collect();
    if let Some(k) = &worker.api_key_env {
        allow.push(k.clone());
    }
    if let Some(p) = crate::config::env_fallback("AF_AGENT_ENV_PASSTHROUGH", lookup) {
        for k in p.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            allow.push(k.to_string());
        }
    }
    // Performance: use &'static str to avoid String allocations for git hygiene pairs
    let pairs = vec![
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "credential.helper"),
        ("GIT_CONFIG_VALUE_0", ""),
    ];
    (pairs, allow)
}

/// The per-attempt scratch home for an agent's tool calls (spec:
/// lifecycle/agent-homes-are-per-attempt-scratch).
///
/// The env allowlist withholds ENVIRONMENT VARIABLES; it does not withhold the
/// FILESYSTEM. An allowlisted `HOME` that pointed at the orchestrator's real
/// home would hand an untrusted agent its SSH keys, cloud credentials, shell
/// history and every other campaign's state — the scope check guards writes
/// inside the worktree, not reads outside it. Pointing `HOME` at a per-attempt
/// scratch directory under the state dir closes that: the agent's `$HOME` is
/// its own, and the real home is outside its view.
///
/// This is the local equivalent of the discipline the big-pickle remote wrapper
/// applies with `env -i` plus a clean per-host `HOME`. `AF_AGENT_HOME=
/// orchestrator` opts out for the rare worker that genuinely needs the
/// operator's credentials; the opt-out is logged on every attempt that uses it.
///
/// Returns the `HOME` pair to inject, or `None` when the opt-out is in effect
/// (the orchestrator's real HOME then flows through the allowlist unchanged).
pub fn agent_home(st: &Settings, task_id: &str, attempt: u32) -> Option<(String, String)> {
    if crate::config::env_fallback("AF_AGENT_HOME", &|k| std::env::var(k).ok())
        .is_some_and(|v| v == "orchestrator")
    {
        eprintln!("  ⚠ {task_id}: AF_AGENT_HOME=orchestrator — the agent sees the orchestrator's real home (opt-out logged)");
        return None;
    }
    let dir = st
        .state_dir
        .join("homes")
        .join(format!("{task_id}-{attempt}"));
    // Best-effort: a home that cannot be created is worse than none, but the
    // attempt must not fail over it — fall back to the scratch path anyway and
    // let the agent's own tools report the missing directory.
    let _ = std::fs::create_dir_all(&dir);
    Some(("HOME".to_string(), dir.to_string_lossy().into_owned()))
}

/// Remove a per-attempt scratch home (spec:
/// lifecycle/agent-homes-are-per-attempt-scratch). Best-effort, like the
/// worktree cleanup it rides with.
pub fn remove_agent_home(st: &Settings, task_id: &str, attempt: u32) {
    let _ = std::fs::remove_dir_all(
        st.state_dir
            .join("homes")
            .join(format!("{task_id}-{attempt}")),
    );
}
