//! Unit tests for the execute split — moved verbatim from the former
//! monolithic `src/execute.rs` (SI-EXEC-SPLIT, pure move). The module is
//! named `testing` (not `tests`) because cargo-llvm-cov's default report
//! excludes files named `tests.rs`, which would silently change the
//! coverage baseline this split must not move.

use super::env::{agent_env, agent_home, remove_agent_home};
use super::gate::{
    classify_failure, gate_error_tail, gate_failure_reason, gate_infra_failure,
    gate_infra_failure_or_none, last_output_line, outcome_name, truncate_accept_echo, FailureClass,
    ACCEPT_ECHO_MARKER, ACCEPT_ECHO_MAX_CHARS,
};
use super::preserve::json_log_body;
use super::prompt::{
    command_argv, read_prompt_template, render_prompt, render_prompt_with_kept_work, spawn_argv,
    DEFAULT_PROMPT,
};
use super::scope::scope_violations;
use super::task::{escalate_turns, failure_context, kept_work_context, parse_accept_report};
use super::*;
use crate::config::{Settings, Task, Worker};
use crate::state::{ContractVerdict, Receipt};
use crate::subprocess::{CmdKind, CmdOut};
use std::fs;
use std::path::PathBuf;

fn worker(api_key_env: Option<&str>) -> Worker {
    Worker {
        name: "w".into(),
        provider: "p".into(),
        model: "m".into(),
        api_key_env: api_key_env.map(str::to_string),
        output: "text".into(),
        args: Vec::new(),
        params_b: None,
        price_per_mtok_usd: None,
        ..Default::default()
    }
}

// spec: sandbox/agent-environment-allowlist#the-allowlisted-home-is-the-scratch-home
#[test]
fn agent_home_is_a_per_attempt_scratch_dir() {
    let dir = std::env::temp_dir().join(format!("af-home-{}", std::process::id()));
    let st = Settings {
        state_dir: dir.clone(),
        ..Default::default()
    };
    std::env::remove_var("AF_AGENT_HOME");
    let pair = agent_home(&st, "A", 3).expect("scratch home by default");
    assert_eq!(pair.0, "HOME");
    assert!(
        pair.1.ends_with("homes/A-3"),
        "the home is per-attempt: {}",
        pair.1
    );
    assert!(
        std::path::Path::new(&pair.1).is_dir(),
        "the scratch home is created"
    );
    remove_agent_home(&st, "A", 3);
    assert!(
        !std::path::Path::new(&pair.1).exists(),
        "the scratch home is removed with the attempt"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// spec: lifecycle/agent-homes-are-per-attempt-scratch#the-opt-out-is-explicit-and-logged
#[test]
fn agent_home_opt_out_is_explicit() {
    let dir = std::env::temp_dir().join(format!("af-home-opt-{}", std::process::id()));
    let st = Settings {
        state_dir: dir.clone(),
        ..Default::default()
    };
    std::env::set_var("AF_AGENT_HOME", "orchestrator");
    assert_eq!(
        agent_home(&st, "A", 1),
        None,
        "the opt-out sees the orchestrator's real home"
    );
    std::env::remove_var("AF_AGENT_HOME");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agent_env_exposes_only_worker_key_plus_git_hygiene() {
    let w = worker(Some("AF_TEST_KEY"));
    let lookup = |k: &str| match k {
        "AF_AGENT_ENV_PASSTHROUGH" => Some("A,B".into()),
        _ => None,
    };
    let (pairs, allow) = agent_env(&w, &lookup);
    // pairs is now Vec<(&'static str, &'static str)>
    assert!(pairs
        .iter()
        .any(|(k, v)| *k == "GIT_TERMINAL_PROMPT" && *v == "0"));
    assert!(pairs
        .iter()
        .any(|(k, v)| *k == "GIT_CONFIG_KEY_0" && *v == "credential.helper"));
    assert!(pairs
        .iter()
        .any(|(k, v)| *k == "GIT_CONFIG_VALUE_0" && v.is_empty()));
    assert!(
        allow.contains(&"AF_TEST_KEY".to_string()),
        "worker api key allowlisted"
    );
    assert!(allow.contains(&"PATH".to_string()));
    assert!(allow.contains(&"A".to_string()) && allow.contains(&"B".to_string()));
    assert!(!allow.contains(&"AF_OTHER_SECRET".to_string()));
}

#[test]
fn agent_env_reads_legacy_tf_passthrough_as_fallback() {
    // The legacy name still works when the AF_* twin is unset.
    let lookup = |k: &str| match k {
        "TF_AGENT_ENV_PASSTHROUGH" => Some("C".to_string()),
        _ => None,
    };
    let (_pairs, allow) = agent_env(&worker(None), &lookup);
    assert!(
        allow.contains(&"C".to_string()),
        "legacy TF_AGENT_ENV_PASSTHROUGH passthrough applies"
    );
}

#[test]
fn agent_env_without_api_key_has_no_key_slot() {
    let (pairs, allow) = agent_env(&worker(None), &|_| None);
    assert!(!allow.iter().any(|k| k.starts_with("AF_")));
    assert_eq!(pairs.len(), 4);
}

#[test]
fn command_argv_substitutes_prompt_and_uses_platform_shell() {
    let (cmd, args) = command_argv(
        "opencode run -m m \"$(cat {prompt})\"",
        &PathBuf::from("/abs/state/prompts/A.md"),
    );
    let joined = format!("{cmd} {}", args.join(" "));
    assert!(joined.contains("/abs/state/prompts/A.md"), "{joined}");
    assert!(
        !joined.contains("{prompt}"),
        "placeholder replaced: {joined}"
    );
}

#[test]
fn worker_command_field_parses_from_json() {
    let w: Worker = serde_json::from_str(
        r#"{"name":"w","provider":"p","model":"m","cli":"pi","command":"x {prompt}"}"#,
    )
    .unwrap();
    assert_eq!(w.command.as_deref(), Some("x {prompt}"));
    // Absent → None (legacy argv dispatch stays the default).
    let w2: Worker =
        serde_json::from_str(r#"{"name":"w","provider":"p","model":"m","cli":"pi"}"#).unwrap();
    assert!(w2.command.is_none());
}

#[test]
fn spawn_argv_prepends_sandbox_wrapper() {
    let mut st = Settings::from_env();
    st.sandbox_cmd = vec!["echo".into(), "wrapped".into()];
    let argv = spawn_argv(&st, &worker(None), &PathBuf::from("p.md"));
    assert_eq!(&argv[..2], &["echo".to_string(), "wrapped".to_string()]);
    assert_eq!(argv[2], "pi");
    assert!(argv.contains(&"-p".to_string()) && argv.contains(&"@p.md".to_string()));

    st.sandbox_cmd.clear();
    let argv = spawn_argv(&st, &worker(None), &PathBuf::from("p.md"));
    assert_eq!(argv[0], "pi", "unset wrapper is a no-op");
}

// spec: config/worker-schema-loading#mcp-false-adds-the-pi-kill-switch
// spec: config/worker-schema-loading#mcp-false-leaves-other-clis-untouched
#[test]
fn spawn_argv_no_mcp_only_for_pi_worker_with_mcp_false() {
    let mut st = Settings::from_env();
    st.sandbox_cmd = vec![];
    // spec: worker-context-memory-mcp — mcp:false + cli:"pi" appends
    // --no-mcp with the built-in flags, before args and always before
    // the -p @file handoff.
    let mut pi_off = worker(None);
    pi_off.cli = "pi".into();
    pi_off.mcp = Some(false);
    pi_off.args = vec!["--flag".into()];
    let argv = spawn_argv(&st, &pi_off, &PathBuf::from("p.md"));
    let nomcp = argv
        .iter()
        .position(|a| a == "--no-mcp")
        .expect("--no-mcp present");
    let model = argv.iter().position(|a| a == "--model").unwrap();
    let flag = argv.iter().position(|a| a == "--flag").unwrap();
    let p = argv.iter().position(|a| a == "-p").unwrap();
    assert!(nomcp > model, "--no-mcp follows --model: {argv:?}");
    assert!(flag > nomcp, "worker args follow --no-mcp: {argv:?}");
    assert_eq!(p, argv.len() - 2, "-p @file stays LAST: {argv:?}");

    // mcp:false on a non-pi CLI: no invented flags (ADR-1).
    let mut oc_off = worker(None);
    oc_off.cli = "opencode".into();
    oc_off.mcp = Some(false);
    let argv = spawn_argv(&st, &oc_off, &PathBuf::from("p.md"));
    assert!(!argv.contains(&"--no-mcp".to_string()), "{argv:?}");

    // mcp absent (legacy) and mcp true: byte-identical legacy argv.
    for mut w in [worker(None), worker(None)] {
        w.cli = "pi".into();
        let argv = spawn_argv(&st, &w, &PathBuf::from("p.md"));
        assert!(!argv.contains(&"--no-mcp".to_string()), "{argv:?}");
        w.mcp = Some(true);
        let argv = spawn_argv(&st, &w, &PathBuf::from("p.md"));
        assert!(!argv.contains(&"--no-mcp".to_string()), "{argv:?}");
    }
}

#[test]
fn spawn_argv_adds_mode_json_only_in_json_output_mode() {
    let mut st = Settings::from_env();
    st.sandbox_cmd = vec![];
    // json mode: `--mode json` rides with the built-in flags — after
    // `--model M`, before the worker's own `args`, never after `-p`.
    let mut w = worker(None);
    w.output = "json".into();
    w.args = vec!["--flag".into()];
    let argv = spawn_argv(&st, &w, &PathBuf::from("p.md"));
    let mode = argv
        .iter()
        .position(|a| a == "--mode")
        .expect("--mode present in json mode");
    assert_eq!(argv[mode + 1], "json");
    let model = argv.iter().position(|a| a == "--model").unwrap();
    assert!(mode > model, "--mode follows --model: {argv:?}");
    let flag = argv.iter().position(|a| a == "--flag").unwrap();
    assert!(flag > mode, "worker args follow --mode: {argv:?}");
    let p = argv.iter().position(|a| a == "-p").unwrap();
    assert_eq!(p, argv.len() - 2, "-p @file stays LAST: {argv:?}");

    // text mode (the default): the legacy argv, byte-identical — no
    // --mode anywhere.
    let text = spawn_argv(&st, &worker(None), &PathBuf::from("p.md"));
    assert!(!text.contains(&"--mode".to_string()), "{text:?}");
    assert_eq!(text.last().unwrap(), "@p.md");
}

#[test]
fn json_log_body_renders_appends_stderr_and_falls_back_to_raw() {
    let t = crate::transcript::parse(
            "{\"type\":\"message_end\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"hi\"}],\"usage\":{\"input\":1,\"output\":1,\"totalTokens\":2}}}\n",
        );
    // Rendered transcript + stderr appended verbatim.
    assert_eq!(
        json_log_body(&t, "RAW", "a warning on stderr"),
        "assistant: hi\nusage: 1 in, 1 out, 2 total\na warning on stderr"
    );
    // Nothing parsed: the raw stdout stays visible so a CLI that
    // ignored `--mode json` is still debuggable from the log.
    let empty = crate::transcript::Transcript::default();
    assert_eq!(
        json_log_body(&empty, "plain text output", ""),
        "plain text output"
    );
    // Nothing at all: nothing appended (the caller skips empty bodies).
    assert_eq!(json_log_body(&empty, "", ""), "");
}

fn receipt_of(task: &str, attempt: u32, outcome: &str, error: Option<&str>) -> Receipt {
    Receipt {
        task: task.into(),
        attempt,
        worker: "w".into(),
        model: "m".into(),
        wall_clock_s: 1.0,
        tokens: None,
        turns: None,
        prompt_tokens: None,
        completion_tokens: None,
        ts: 0,
        outcome: outcome.into(),
        error: error.map(|e| e.into()),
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
fn scope_violations_empty_scope_allows_any_file() {
    let changed = vec!["src/a.rs".to_string(), "docs/b.md".to_string()];
    assert!(scope_violations(&changed, &[]).is_empty());
}

#[test]
fn scope_violations_flags_paths_no_entry_matches() {
    let changed = vec!["in_scope.txt".to_string(), "out_of_scope.txt".to_string()];
    let scope = vec!["in_scope.txt".to_string()];
    assert_eq!(
        scope_violations(&changed, &scope),
        vec!["out_of_scope.txt".to_string()]
    );
}

#[test]
fn scope_violations_honors_glob_prefix_like_the_scheduler() {
    let changed = vec!["src/execute.rs".to_string(), "tests/x.rs".to_string()];
    let scope = vec!["src/*".to_string()];
    assert_eq!(
        scope_violations(&changed, &scope),
        vec!["tests/x.rs".to_string()]
    );
}

// spec: lifecycle/kept-work-is-named-in-the-retry-prompt
// spec: lifecycle/kept-work-is-named-in-the-retry-prompt#a-seeded-attempt-says-the-work-is-present
#[test]
fn kept_work_names_the_seeded_branch_without_a_restore_instruction() {
    let out = kept_work_context(Some(("tf/A-rejected-3-100", true))).unwrap();
    assert!(
        out.contains("tf/A-rejected-3-100"),
        "names the branch: {out}"
    );
    assert!(out.contains("ALREADY"), "says the work is present: {out}");
    assert!(
        !out.contains("cherry-pick") && !out.contains("git checkout"),
        "a seeded attempt gets NO restore instruction: {out}"
    );
}

// spec: lifecycle/kept-work-is-named-in-the-retry-prompt#retry-prompt-names-the-kept-branch
#[test]
fn kept_work_gives_a_restore_instruction_when_not_seeded() {
    let out = kept_work_context(Some(("tf/A-rejected-3-100", false))).unwrap();
    assert!(
        out.contains("tf/A-rejected-3-100"),
        "names the branch: {out}"
    );
    assert!(
        out.contains("git cherry-pick <oldest>^..tf/A-rejected-3-100"),
        "gives the cherry-pick form: {out}"
    );
    assert!(
        out.contains("git checkout tf/A-rejected-3-100 -- ."),
        "gives the checkout form: {out}"
    );
    assert!(
        out.contains("does NOT contain"),
        "says the worktree lacks it: {out}"
    );
}

// spec: lifecycle/turn-cap-continuation-attempt#continuation-without-kept-work-starts-fresh
#[test]
fn kept_work_is_absent_when_nothing_was_kept() {
    assert_eq!(kept_work_context(None), None);
}

#[test]
fn render_prompt_substitutes_the_kept_work_token() {
    let st = Settings::default();
    let task = Task {
        id: "A".into(),
        title: "t".into(),
        ..Default::default()
    };
    let worker = Worker {
        name: "w".into(),
        ..Default::default()
    };
    // Without the fact: no section at all.
    let plain = render_prompt(&st, &task, &worker, None, 2, 3);
    assert!(
        !plain.contains("## Work kept") && !plain.contains("## Work already"),
        "nothing kept renders no section: {plain}"
    );
    // Seeded: the work-is-present section.
    let seeded = render_prompt_with_kept_work(
        &st,
        &task,
        &worker,
        None,
        2,
        3,
        Some(("tf/A-rejected-1-5", true)),
    );
    assert!(seeded.contains("## Work already in your worktree"));
    assert!(seeded.contains("tf/A-rejected-1-5"));
    // Not seeded: the restore section.
    let unseeded = render_prompt_with_kept_work(
        &st,
        &task,
        &worker,
        None,
        2,
        3,
        Some(("tf/A-rejected-1-5", false)),
    );
    assert!(unseeded.contains("## Work kept from a previous attempt"));
    assert!(unseeded.contains("git cherry-pick"));
}

#[test]
fn render_prompt_appends_kept_work_for_a_template_without_the_token() {
    let dir = std::env::temp_dir().join(format!("af-kept-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let tpl = dir.join("tpl.md");
    std::fs::write(&tpl, "TASK {{TASK_ID}}").expect("write the template");
    let st = Settings {
        prompt_file: tpl.clone(),
        ..Default::default()
    };
    let task = Task {
        id: "A".into(),
        title: "t".into(),
        ..Default::default()
    };
    let worker = Worker {
        name: "w".into(),
        ..Default::default()
    };
    let out = render_prompt_with_kept_work(
        &st,
        &task,
        &worker,
        None,
        2,
        3,
        Some(("tf/A-rejected-1-5", false)),
    );
    assert!(
        out.contains("git cherry-pick"),
        "a template without the token still gets the section: {out}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn failure_context_first_attempt_has_no_block() {
    assert!(failure_context(&[], "A", 1).is_none());
}

#[test]
fn failure_context_lists_only_earlier_failures_of_this_task() {
    let rs = vec![
        receipt_of("A", 1, "failed", Some("agent exited NonZero (code 7)")),
        receipt_of("B", 1, "failed", Some("other task")),
        receipt_of("A", 2, "failed", Some("gate failed (exit 1)")),
        receipt_of("A", 3, "merged", None),
    ];
    let ctx = failure_context(&rs, "A", 3).unwrap();
    assert!(ctx.contains("attempt 1: agent exited NonZero (code 7)"));
    assert!(ctx.contains("attempt 2: gate failed (exit 1)"));
    assert!(!ctx.contains("other task"), "other tasks excluded");
    assert!(!ctx.contains("merged"), "merged attempts excluded");
}

#[test]
// spec: lifecycle/retry-prompts-reuse-the-gate-failure-receipt#retry-prompt-shows-the-gate-s-failing-line
fn failure_context_shows_gate_failing_tail() {
    // A gate-failure receipt carries the failing tail (change A), and
    // the retry prompt's "Previous attempts" block quotes it verbatim.
    let rs = vec![receipt_of(
        "A",
        1,
        "failed",
        Some("acceptance gate failed (exit 1): YAML-FAIL k8s/openedusuite/deploy-drawio.yaml"),
    )];
    let ctx = failure_context(&rs, "A", 2).unwrap();
    assert!(
        ctx.contains("YAML-FAIL k8s/openedusuite/deploy-drawio.yaml"),
        "retry prompt shows the gate's failing line: {ctx}"
    );
    assert!(
        ctx.contains("acceptance gate failed (exit 1)"),
        "retry prompt shows the gate exit code: {ctx}"
    );
}

#[test]
// spec: lifecycle/retry-prompts-reuse-the-gate-failure-receipt#first-attempt-and-non-gate-failures-are-unchanged
fn failure_context_first_attempt_has_no_block_for_gate_failure() {
    // A first attempt renders no "Previous attempts" block at all,
    // even when the failure is a gate failure.
    let rs = vec![receipt_of(
        "A",
        1,
        "failed",
        Some("acceptance gate failed (exit 1): YAML-FAIL"),
    )];
    assert!(
        failure_context(&rs, "A", 1).is_none(),
        "first attempt renders no previous-attempts block"
    );
}

fn receipt_with_contracts(
    task: &str,
    attempt: u32,
    outcome: &str,
    contracts: &[(&str, &str)],
) -> Receipt {
    Receipt {
        task: task.into(),
        attempt,
        worker: "w".into(),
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
        contracts: Some(
            contracts
                .iter()
                .map(|(name, verdict)| ContractVerdict {
                    contract: name.to_string(),
                    verdict: verdict.to_string(),
                })
                .collect(),
        ),
        failure_class: None,
        receipt_version: 1,
        af_version: None,
        base_commit: None,
        commit: None,
        gate: None,
    }
}

#[test]
fn failure_context_appends_failing_contracts_from_prior_receipts() {
    let rs = vec![
        receipt_with_contracts("A", 1, "failed", &[("C-M1", "fail"), ("C-M2", "fail")]),
        receipt_with_contracts("B", 1, "failed", &[("C-OTHER", "fail")]),
    ];
    let ctx = failure_context(&rs, "A", 2).unwrap();
    assert!(ctx.contains("C-M1"), "failing contract seeded: {ctx}");
    assert!(ctx.contains("C-M2"), "failing contract seeded: {ctx}");
    assert!(
        !ctx.contains("C-OTHER"),
        "other task's contracts excluded: {ctx}"
    );
}

#[test]
fn failure_context_skips_pass_contracts_and_omits_empty_failing_list() {
    let rs = vec![receipt_with_contracts(
        "A",
        1,
        "failed",
        &[("C-M1", "pass"), ("C-M2", "pass")],
    )];
    let ctx = failure_context(&rs, "A", 2).unwrap();
    assert!(
        !ctx.contains("failing contracts:"),
        "no failing line when all pass: {ctx}"
    );
    let rs2 = vec![receipt_with_contracts(
        "A",
        1,
        "failed",
        &[("C-M1", "pass"), ("C-M2", "fail")],
    )];
    let ctx2 = failure_context(&rs2, "A", 2).unwrap();
    assert!(ctx2.contains("C-M2"), "failing contract seeded: {ctx2}");
    assert!(!ctx2.contains("C-M1"), "passing contract excluded: {ctx2}");
}

#[test]
fn outcome_name_maps_verified_to_verified_string() {
    // The production outcome→receipt-string mapping must treat a verified
    // attempt as "verified" (exercises the real `outcome_name` fn).
    assert_eq!(outcome_name(&Outcome::Verified), "verified");
    assert_eq!(outcome_name(&Outcome::Merged), "merged");
    assert_eq!(outcome_name(&Outcome::Failed("x".into())), "failed");
}

#[test]
// spec: state/failure-class-on-receipts#provider-signal-reasons-classify-as-infra
fn classify_failure_tags_infra_signals() {
    let infra = [
            "agent exited Timeout (code -)",
            "agent stalled: produced no output for 30s (stall window, AF_AGENT_STALL_S=30); killed before agent_timeout_s=3600",
            "agent exited Missing (code -)",
            "agent exited Killed (code -)",
            "harness: turn cap 12 reached",
            "harness: HTTP 429 Too Many Requests",
            "harness failed (ProviderError)",
            "cannot write prompt: read-only file system",
            "cannot commit the agent's uncommitted work: index.lock exists",
            "cannot compute attempt diff (main...HEAD): fatal: bad revision",
            // wo-finish 2026-12-02: 24 tasks whose ids were not branch names died
            // here before any agent ran — and were booked as 24 verdicts against
            // the WORKER. The environment failed; the agent never started.
            "worktree add failed (NonZero): Preparing worktree (new branch 'tf/t hosts ai client')",
        ];
    for e in infra {
        assert_eq!(classify_failure(e), "infra", "expected infra for: {e}");
    }
}

#[test]
// spec: state/failure-class-on-receipts#work-judgement-reasons-classify-as-agent
fn classify_failure_tags_agent_signals() {
    let agent = [
            "agent exited NonZero (code 7)",
            "gate failed (exit 1): test -f DONE.txt",
            "scope violation: src/lib.rs outside scope [\"src/**\"]",
            "zero commits: attempt branch carries no commits beyond main; use the wildcard for empty scope if intended",
            "merge of tf/A-1-123 reported success but the base does not contain it",
            "no change produced",
        ];
    for e in agent {
        assert_eq!(classify_failure(e), "agent", "expected agent for: {e}");
    }
}

// spec: state/failure-class-on-receipts#a-gate-verdict-is-never-reclassified-by-its-own-output
#[test]
fn a_gate_verdict_is_never_reclassified_by_its_own_output() {
    // The af-evidence bug: the 22 signals ran against the WHOLE reason,
    // gate tail included, so a gate that merely PRINTED one of those
    // words while rejecting the work flipped a real verdict to `infra`.
    let verdicts = [
        "acceptance gate failed (exit 1): error[E0425]: cannot find value `x`",
        "acceptance gate failed (exit 1): error: unable to find missing dependency",
        "acceptance gate failed (exit 1): test timed out waiting for the service",
        "acceptance gate failed (exit 1): connection refused by the fixture",
        "acceptance gate failed (exit 1): worktree mismatch in the checkout",
        "acceptance gate failed (exit 1): killed by the test harness",
    ];
    for e in verdicts {
        assert_eq!(
            classify_failure(e),
            "agent",
            "a gate verdict stays a verdict, whatever it printed: {e}"
        );
    }
}

// spec: lifecycle/pre-dispatch-reuse-of-an-archived-branch#a-gate-infrastructure-failure-keeps-the-archive-salvageable
// spec: state/failure-class-on-receipts#a-gate-infrastructure-failure-does-not-spend-the-budget
// spec: state/failure-class-on-receipts#a-gate-that-could-not-run-is-infrastructure
#[test]
fn a_gate_that_could_not_run_is_infrastructure() {
    let infra = [
        // af-evidence ISSUE-5B attempt 3: every test panicked on a full
        // filesystem — the gate evaluated NOTHING and cost 3,079 s.
        "acceptance gate failed (exit 1): thread 'main' panicked at StorageFull",
        "acceptance gate failed (exit 1): No space left on device",
        "acceptance gate failed (exit 1): os error 28 (No space left on device)",
        // The gate binary could not start.
        "acceptance gate failed (exit 127): scripts/af-gate-remote.sh: command not found",
        "acceptance gate failed (exit 126): permission denied",
        // Killed by a signal / the accept timeout (no status at all).
        "acceptance gate failed (exit 137): (killed)",
        "acceptance gate failed (exit -): (accept timeout)",
    ];
    for e in infra {
        assert_eq!(
            classify_failure(e),
            "infra",
            "a gate that could not evaluate the work is infrastructure: {e}"
        );
        assert!(gate_infra_failure_or_none(e), "salvageable: {e}");
    }
}

// spec: state/failure-class-on-receipts#a-silent-gate-is-still-a-verdict
#[test]
fn a_silent_gate_is_still_a_verdict() {
    // af-evidence EV-5-DOCS: an acceptance command built from `grep -q`
    // printed NOTHING when it failed, so five attempts were lost to an
    // undiagnosable `(gate produced no output; exit 1)`. That marker is a
    // REAL verdict — a quiet failing grep is the gate rejecting the work —
    // so it must not be reclassified as infrastructure.
    let e = "acceptance gate failed (exit 1): (gate produced no output; exit 1)";
    assert_eq!(
        classify_failure(e),
        "agent",
        "a silent gate rejected the work"
    );
    assert!(
        !gate_infra_failure_or_none(e),
        "and it does not earn a budget credit"
    );
}

// spec: state/failure-class-on-receipts#a-gate-that-could-not-run-is-infrastructure
#[test]
fn failure_class_enum_mirrors_classify_failure_for_infra_gates() {
    // The typed twin must agree with the string classifier on BOTH sides
    // of the gate-infra line — one decision, two carriers.
    let infra = [
        "acceptance gate failed (exit 1): thread 'main' panicked at StorageFull",
        "acceptance gate failed (exit 127): gate.sh: command not found",
        "acceptance gate failed (exit -): (accept timeout)",
    ];
    for e in infra {
        assert_eq!(
            FailureClass::of(e),
            FailureClass::Infra,
            "expected the typed infra class for: {e}"
        );
        assert_eq!(FailureClass::of(e).as_str(), "infra");
    }
    let agent = [
        "acceptance gate failed (exit 1): error[E0425]: cannot find value `x`",
        "acceptance gate failed (exit 1): (gate produced no output; exit 1)",
    ];
    for e in agent {
        assert_eq!(
            FailureClass::of(e),
            FailureClass::Agent,
            "expected the typed agent class for: {e}"
        );
        assert_eq!(FailureClass::of(e).as_str(), "agent");
    }
}

#[test]
fn a_non_gate_reason_falls_through_to_the_signal_table() {
    // The gate rules apply ONLY to gate reasons; everything else keeps
    // the 22-signal classification untouched.
    assert_eq!(gate_infra_failure("agent exited Timeout (code -)"), None);
    assert_eq!(classify_failure("agent exited Timeout (code -)"), "infra");
    assert_eq!(gate_infra_failure("scope violation: x outside scope"), None);
    assert_eq!(classify_failure("scope violation: x"), "agent");
}

#[test]
// spec: state/failure-class-on-receipts#a-cli-transport-abort-is-infra
// spec: state/failure-class-on-receipts#a-silent-cli-death-is-named
// World-Office receipt forensics (2026-11-24): 160 of 167 "agent"
// failures were 5–7s transport aborts whose cause lived only in the
// per-task log. With the last output line on the reason, the same
// single classifier sees the real signal.
fn classify_failure_reads_the_agents_last_output_line() {
    let infra = [
            "agent exited NonZero (code 1); last output: Request was aborted",
            "agent exited NonZero (code 1); last output: Error: socket hang up ECONNRESET",
            "agent exited NonZero (code 1); last output: 429 Too Many Requests",
            "agent exited NonZero (code 1); last output: provider empty response (no text, no tool_calls)",
            "agent produced no output (exit 1) after 5s",
            // The verbatim last line of the 164-death incident.
            "agent exited NonZero (code 1); last output: No API key found for openai.",
            "agent exited NonZero (code 1); last output: Error: Model \"tud/x\" not found for provider \"openai\"",
        ];
    for e in infra {
        assert_eq!(classify_failure(e), "infra", "expected infra for: {e}");
    }
    let agent = [
        "agent exited NonZero (code 1); last output: Error: file not found: foo.rs",
        "agent exited NonZero (code 1); last output: error: expected 3 arguments, found 2",
    ];
    for e in agent {
        assert_eq!(classify_failure(e), "agent", "expected agent for: {e}");
    }
}

#[test]
// spec: state/failure-class-on-receipts#a-cli-crash-report-with-a-trailing-docs-pointer-names-the-cause
fn last_output_line_picks_last_nonempty_line_strips_ansi_and_caps() {
    let mk = |s: &str, e: &str| CmdOut {
        kind: CmdKind::NonZero,
        code: Some(1),
        stdout: s.into(),
        stderr: e.into(),
    };
    // stderr after stdout wins (combined order); blank lines skipped.
    assert_eq!(
        last_output_line(&mk("step 1\nstep 2\n", "\nRequest was aborted\n")),
        Some("Request was aborted".into())
    );
    // ANSI colour escapes are stripped so the classifier sees words.
    assert_eq!(
        last_output_line(&mk("", "\u{1b}[31mError: socket hang up\u{1b}[0m")),
        Some("Error: socket hang up".into())
    );
    // Long lines are capped at 160 chars so the receipt stays readable.
    let long = "x".repeat(400);
    assert_eq!(last_output_line(&mk("", &long)).map(|l| l.len()), Some(160));
    // No output at all → None (caller emits the silent-death reason).
    assert_eq!(last_output_line(&mk("", " \n")), None);
    // The verbatim pi crash report of the 164-death World-Office incident:
    // the real cause sits ABOVE a trailing docs pointer. The cause wins
    // over the literal last line — this is the whole point of the fix.
    let incident = "Warning: Model \"tud/x\" not found for provider \"openai\". Using custom model id.\n\
                       No API key found for openai.\n\nUse /login to log into a provider via OAuth or API key. See:\n  \
                       /home/u/.bun/install/global/node_modules/pi/docs/providers.md\n  \
                       /home/u/.bun/install/global/node_modules/pi/docs/models.md";
    let line = last_output_line(&mk("", incident)).unwrap();
    // Either cause line is right; the trailing docs pointer is wrong.
    assert!(
        line.contains("No API key") || line.contains("not found for provider"),
        "got a non-cause line: {line}"
    );
    assert_eq!(
        classify_failure(&format!(
            "agent exited NonZero (code 1); last output: {line}"
        )),
        "infra"
    );
}

#[test]
// spec: lifecycle/turn-cap-escalation-on-retry#non-cap-retries-keep-the-configured-cap
fn escalate_turns_no_prior_cap_failure_passes_base_through() {
    let rs = vec![
        receipt_of("A", 1, "failed", Some("agent exited NonZero (code 7)")),
        receipt_of("A", 2, "failed", Some("gate failed (exit 1)")),
    ];
    assert_eq!(escalate_turns(&rs, "A", 3, Some(12)), Some(12));
    assert_eq!(escalate_turns(&rs, "A", 3, None), None);
}

#[test]
// spec: lifecycle/turn-cap-escalation-on-retry
// spec: lifecycle/turn-cap-escalation-on-retry#retry-after-turn-cap-death-doubles-the-budget
// spec: lifecycle/turn-cap-escalation-on-retry#escalation-survives-resume
fn escalate_turns_doubles_after_cap_death() {
    let rs = vec![receipt_of(
        "A",
        1,
        "failed",
        Some("harness: turn cap 12 reached"),
    )];
    assert_eq!(escalate_turns(&rs, "A", 2, Some(12)), Some(24));
    // even when the config said None, the evidence drives the budget
    assert_eq!(escalate_turns(&rs, "A", 2, None), Some(24));
}

#[test]
// spec: lifecycle/turn-cap-escalation-on-retry#escalation-is-bounded
fn escalate_turns_takes_the_max_and_clamps_at_ceiling() {
    let rs = vec![
        receipt_of("A", 1, "failed", Some("harness: turn cap 12 reached")),
        receipt_of("A", 2, "failed", Some("harness: turn cap 128 reached")),
    ];
    assert_eq!(escalate_turns(&rs, "A", 3, Some(12)), Some(128));
}

#[test]
// The bound must sit ABOVE the worker's own cap: with max_turns 160 and a
// prior cap of 160, "escalation" clamped to 128 and gave the retry LESS
// than the attempt that died (wo-finish FLOAT-BOX, attempt 4).
fn escalate_turns_never_goes_below_the_configured_cap() {
    let rs = vec![receipt_of(
        "A",
        2,
        "failed",
        Some("harness: turn cap 160 reached"),
    )];
    assert_eq!(escalate_turns(&rs, "A", 5, Some(160)), Some(320));
}

#[test]
fn escalate_turns_ignores_other_tasks_and_other_errors() {
    let rs = vec![
        receipt_of("B", 1, "failed", Some("harness: turn cap 64 reached")),
        receipt_of("A", 1, "merged", Some("harness: turn cap 64 reached")),
    ];
    assert_eq!(escalate_turns(&rs, "A", 2, Some(12)), Some(12));
}

#[test]
fn render_prompt_uses_custom_template_when_configured() {
    let dir = std::env::temp_dir().join(format!("af-prompt-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let tpl = dir.join("tpl.md");
    std::fs::write(
        &tpl,
        "# {{TASK_ID}}: {{TASK_TITLE}}
scope: {{SCOPE}}
accept: {{ACCEPTANCE}}
model {{MODEL}}/{{PROVIDER}}
",
    )
    .unwrap();
    let st = crate::config::Settings {
        repo_dir: dir.clone(),
        state_dir: dir.clone(),
        worktree_root: dir.clone(),
        max_parallel: 1,
        branch_prefix: "tf".into(),
        poll_secs: 1,
        agent_max_turns: 0,
        gate_env: vec![],
        tasks_file: dir.join("t.json"),
        workers_file: dir.join("w.json"),
        prompt_file: tpl.clone(),
        agent_timeout_s: 60,
        agent_stall_s: 0,
        max_wall_clock_s: 0,
        max_tokens: 0,
        sandbox_cmd: vec![],
    };
    let task = crate::config::Task {
        id: "X1".into(),
        title: "do things".into(),
        scope: vec!["a.md".into(), "b.md".into()],
        acceptance_prose: Some("test -f done".into()),
        ..Default::default()
    };
    let worker = crate::config::Worker {
        name: "w".into(),
        provider: "openai".into(),
        model: "gpt-x".into(),
        enabled: true,
        cli: "c".into(),
        output: "text".into(),
        args: Vec::new(),
        params_b: None,
        price_per_mtok_usd: None,
        ..Default::default()
    };
    let out = render_prompt(
        &st,
        &task,
        &worker,
        Some(
            "

## Previous attempts on this task
- attempt 1: boom
",
        ),
        1,
        3,
    );
    assert!(out.contains("# X1: do things"));
    assert!(
        out.contains(
            "a.md
b.md"
        ),
        "scope list joined"
    );
    assert!(out.contains("test -f done"));
    assert!(out.contains("gpt-x/openai"));
    assert!(out.contains("attempt 1: boom"), "context appended");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parse_accept_report_reads_verdict_map_sorted_by_key() {
    let dir = std::env::temp_dir().join(format!("af-accept-rep-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    std::fs::write(
        dir.join("accept_report.json"),
        r#"{"C-M2":"fail","C-M1":"pass","C-A1":"pass"}"#,
    )
    .unwrap();
    let got = parse_accept_report(&dir).unwrap();
    // Sorted by contract key: C-A1, C-M1, C-M2.
    let keys: Vec<&str> = got.iter().map(|c| c.contract.as_str()).collect();
    assert_eq!(keys, vec!["C-A1", "C-M1", "C-M2"]);
    assert_eq!(got[0].verdict, "pass");
    assert_eq!(got[1].verdict, "pass");
    assert_eq!(got[2].verdict, "fail");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parse_accept_report_missing_file_returns_none() {
    let dir = std::env::temp_dir().join(format!("af-accept-miss-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    assert!(
        parse_accept_report(&dir).is_none(),
        "missing report is best-effort"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parse_accept_report_bad_json_returns_none() {
    let dir = std::env::temp_dir().join(format!("af-accept-bad-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    std::fs::write(dir.join("accept_report.json"), "not json").expect("write the report");
    assert!(parse_accept_report(&dir).is_none(), "bad report is ignored");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parse_accept_report_non_string_value_returns_none() {
    let dir = std::env::temp_dir().join(format!("af-accept-nonstr-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    std::fs::write(dir.join("accept_report.json"), r#"{"C-M1":1}"#).expect("write the report");
    assert!(
        parse_accept_report(&dir).is_none(),
        "non-string verdict is ignored"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parse_accept_report_empty_object_returns_none() {
    let dir = std::env::temp_dir().join(format!("af-accept-empty-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    std::fs::write(dir.join("accept_report.json"), r#"{}"#).expect("write the report");
    assert!(
        parse_accept_report(&dir).is_none(),
        "empty report is ignored"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

fn settings_with_prompt_file(prompt_file: PathBuf) -> Settings {
    let mut st = Settings::from_env();
    st.prompt_file = prompt_file;
    st
}

/// A task's `notes` reach the agent: through `{{NOTES}}` when the template
/// has it, appended when a custom template omits it (the hardening contract
/// every other placeholder gets). Before this, serde dropped the field.
#[test]
fn missing_prompt_template_is_reported_not_swallowed() {
    let d = std::env::temp_dir().join(format!("af-prompt-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    let e = read_prompt_template(&d.join("prompts/worker.md")).unwrap_err();
    // Typed-error contract (task dg-improve-errors): a Config-class Error
    // whose message is the pre-typed warning, verbatim.
    assert!(
        matches!(e, crate::execute::error::Error::Config(_)),
        "unreadable template is a typed Config error: {e:?}"
    );
    let e = e.to_string();
    assert!(e.contains("not readable"), "{e}");
    assert!(e.contains("using the built-in template"), "{e}");
    fs::create_dir_all(&d).expect("create the template dir");
    fs::write(d.join("t.md"), "hi {{NOTES}}").expect("write the template");
    assert_eq!(
        read_prompt_template(&d.join("t.md")).unwrap(),
        "hi {{NOTES}}"
    );
    let _ = fs::remove_dir_all(&d);
}

#[test]
fn prompt_carries_task_notes_and_appends_when_the_template_omits_the_placeholder() {
    let base = crate::config::Task {
        id: "N1".into(),
        title: "noted".into(),
        notes: Some("Consult the graph before planning.".into()),
        ..Default::default()
    };
    // Built-in template: the NOTES section renders, nothing is appended.
    let out = render_prompt(&Settings::default(), &base, &worker(None), None, 1, 3);
    assert!(out.contains("Consult the graph before planning."), "{out}");
    assert!(
        !out.contains("{{#NOTES}}") && !out.contains("{{NOTES}}"),
        "{out}"
    );
    // Custom template without the placeholder: appended, so notes are never
    // silently dropped.
    let dir = std::env::temp_dir().join(format!("af-notes-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("worker.md");
    std::fs::write(
        &path,
        "T: {{TASK_ID}}\n{{SCOPE}}\n{{ACCEPTANCE}}\n{{ACCEPT_CMD}}\n",
    )
    .unwrap();
    let out = render_prompt(
        &settings_with_prompt_file(path.clone()),
        &base,
        &worker(None),
        None,
        1,
        3,
    );
    assert!(
        out.contains("## Notes (auto-appended)\nConsult the graph before planning."),
        "{out}"
    );
    // No notes: no section, no append.
    let bare = crate::config::Task {
        notes: None,
        ..base.clone()
    };
    let out = render_prompt(
        &settings_with_prompt_file(path),
        &bare,
        &worker(None),
        None,
        1,
        3,
    );
    assert!(!out.contains("Notes"), "{out}");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn prompt_includes_accept_command() {
    let task = crate::config::Task {
        id: "G1".into(),
        title: "gate task".into(),
        scope: vec!["src/lib.rs".into()],
        accept: Some("cargo test --all-features --locked".into()),
        ..Default::default()
    };
    // Default template (configured prompt file does not exist).
    let st = settings_with_prompt_file(PathBuf::from("no-such-default-template.md"));
    let out = render_prompt(&st, &task, &worker(None), None, 1, 3);
    assert!(
        out.contains("cargo test --all-features --locked"),
        "default prompt must embed the task's exact accept gate command"
    );
    // Custom template using the {{ACCEPT_CMD}} placeholder.
    let dir = std::env::temp_dir().join(format!("af-accept-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let tpl = dir.join("tpl.md");
    std::fs::write(&tpl, "run this: {{ACCEPT_CMD}}\n").unwrap();
    let out = render_prompt(
        &settings_with_prompt_file(tpl.clone()),
        &task,
        &worker(None),
        None,
        1,
        3,
    );
    assert!(
        out.contains("cargo test --all-features --locked"),
        "custom template must embed the task's exact accept gate command"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn render_prompt_strips_scope_conditional_markers() {
    let task = crate::config::Task {
        id: "S1".into(),
        title: "strip markers".into(),
        scope: vec!["a.rs".into()],
        accept: Some("true".into()),
        ..Default::default()
    };
    // DEFAULT_PROMPT itself contains the markers — they must not survive.
    assert!(DEFAULT_PROMPT.contains("{{#SCOPE}}"));
    let st = settings_with_prompt_file(PathBuf::from("no-such-default-template.md"));
    let out = render_prompt(&st, &task, &worker(None), None, 1, 3);
    assert!(!out.contains("{{#SCOPE}}"), "opening marker stripped");
    assert!(!out.contains("{{/SCOPE}}"), "closing marker stripped");
    assert!(out.contains("Files you are allowed to modify:"));
    assert!(out.contains("a.rs"), "scope content survives the strip");
}

#[test]
fn render_prompt_appends_missing_scope_and_acceptance_for_custom_template() {
    let dir = std::env::temp_dir().join(format!("af-missing-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    // Template carries NO {{SCOPE}}, {{ACCEPTANCE}} or {{ACCEPT_CMD}} —
    // the f961ffe failure mode: placeholders silently unsubstituted.
    let tpl = dir.join("bare.md");
    std::fs::write(&tpl, "Task {{TASK_ID}}: {{TASK_TITLE}}\n").unwrap();
    let task = crate::config::Task {
        id: "M1".into(),
        title: "missing placeholders".into(),
        scope: vec!["src/one.rs".into(), "src/two.rs".into()],
        accept: Some("cargo test --test cli".into()),
        acceptance_prose: Some("cli suite green".into()),
        ..Default::default()
    };
    let out = render_prompt(
        &settings_with_prompt_file(tpl.clone()),
        &task,
        &worker(None),
        None,
        1,
        3,
    );
    assert!(
        out.contains("src/one.rs\nsrc/two.rs"),
        "scope appended even though template omits {{SCOPE}}"
    );
    assert!(
        out.contains("cli suite green"),
        "acceptance appended even though template omits {{ACCEPTANCE}}"
    );
    assert!(
        out.contains("cargo test --test cli"),
        "gate command appended even though template omits {{ACCEPT_CMD}}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
// spec: lifecycle/prompt-rendering#task-context-is-injected
fn render_prompt_injects_task_context() {
    use crate::config::TaskContext;
    let task = crate::config::Task {
        id: "C1".into(),
        title: "context task".into(),
        scope: vec!["src/lib.rs".into()],
        accept: Some("true".into()),
        context: Some(TaskContext::Text("read docs/CONVENTIONS.md first".into())),
        ..Default::default()
    };
    let dir = std::env::temp_dir().join(format!("af-ctx-inj-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let tpl = dir.join("tpl.md");
    std::fs::write(&tpl, "## Context\n{{CONTEXT}}\n").unwrap();
    let out = render_prompt(
        &settings_with_prompt_file(tpl),
        &task,
        &worker(None),
        None,
        1,
        3,
    );
    assert!(
        out.contains("read docs/CONVENTIONS.md first"),
        "{{CONTEXT}} must be replaced by the task's context"
    );
    assert!(!out.contains("{{CONTEXT}}"), "no placeholder may leak");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
// spec: lifecycle/prompt-rendering#conditional-context-section-vanishes-when-unset
fn render_prompt_conditional_context_section_drops_when_unset() {
    let task = crate::config::Task {
        id: "C2".into(),
        title: "no context".into(),
        scope: vec!["src/lib.rs".into()],
        accept: Some("true".into()),
        // context deliberately absent
        ..Default::default()
    };
    let dir = std::env::temp_dir().join(format!("af-ctx-drop-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let tpl = dir.join("tpl.md");
    std::fs::write(
        &tpl,
        "Task header\n{{#CONTEXT}}Remember:{{CONTEXT}}{{/CONTEXT}}\ntail\n",
    )
    .unwrap();
    let out = render_prompt(
        &settings_with_prompt_file(tpl),
        &task,
        &worker(None),
        None,
        1,
        3,
    );
    assert!(
        !out.contains("{{#CONTEXT}}"),
        "opening conditional marker must not leak"
    );
    assert!(
        !out.contains("{{/CONTEXT}}"),
        "closing conditional marker must not leak"
    );
    assert!(
        !out.contains("Remember:"),
        "the whole section drops when the task declares no context"
    );
    assert!(
        out.contains("Task header") && out.contains("tail"),
        "rest preserved"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
// spec: lifecycle/prompt-rendering#conditional-context-section-vanishes-when-unset
fn render_prompt_conditional_context_section_stays_when_set() {
    use crate::config::TaskContext;
    let task = crate::config::Task {
        id: "C3".into(),
        title: "with context".into(),
        scope: vec!["src/lib.rs".into()],
        accept: Some("true".into()),
        context: Some(TaskContext::Text("read CONVENTIONS".into())),
        ..Default::default()
    };
    let dir = std::env::temp_dir().join(format!("af-ctx-keep-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let tpl = dir.join("tpl.md");
    std::fs::write(&tpl, "{{#CONTEXT}}Remember:{{CONTEXT}}{{/CONTEXT}}\n").unwrap();
    let out = render_prompt(
        &settings_with_prompt_file(tpl),
        &task,
        &worker(None),
        None,
        1,
        3,
    );
    assert!(
        out.contains("Remember:read CONVENTIONS"),
        "active section keeps its content with the context substituted"
    );
    assert!(
        !out.contains("{{#CONTEXT}}") && !out.contains("{{/CONTEXT}}"),
        "markers stripped when active"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
// spec: lifecycle/prompt-rendering#a-task-context-template-that-omits-the-placeholder-is-repaired
fn render_prompt_appends_task_context_when_template_omits_placeholder() {
    use crate::config::TaskContext;
    let task = crate::config::Task {
        id: "C4".into(),
        title: "context task".into(),
        scope: vec!["src/lib.rs".into()],
        accept: Some("true".into()),
        context: Some(TaskContext::Text("no placeholder here".into())),
        ..Default::default()
    };
    let dir = std::env::temp_dir().join(format!("af-ctx-append-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    // Template carries NO {{CONTEXT}} — the context must not be dropped.
    let tpl = dir.join("bare.md");
    std::fs::write(&tpl, "Task {{TASK_ID}}: {{TASK_TITLE}}\n").unwrap();
    let out = render_prompt(
        &settings_with_prompt_file(tpl.clone()),
        &task,
        &worker(None),
        None,
        1,
        3,
    );
    assert!(
        out.contains("## Task context") && out.contains("no placeholder here"),
        "context appended as a Task context section"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
// spec: lifecycle/prompt-rendering#retry-prompt-names-the-earlier-failure
fn render_prompt_previous_error_substitutes_into_token() {
    let task = crate::config::Task {
        id: "P1".into(),
        title: "retry".into(),
        scope: vec!["src/lib.rs".into()],
        accept: Some("true".into()),
        ..Default::default()
    };
    let dir = std::env::temp_dir().join(format!("af-prev-inj-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let tpl = dir.join("tpl.md");
    // Token SITS in the middle of the template: substitution must land
    // THERE, not be double-appended at the end.
    std::fs::write(&tpl, "Head\n{{PREVIOUS_ERROR}}\nFoot\n").unwrap();
    let block = "\n## Previous attempts\n- attempt 1: gate boom\n";
    let out = render_prompt(
        &settings_with_prompt_file(tpl),
        &task,
        &worker(None),
        Some(block),
        1,
        3,
    );
    assert!(out.contains("Head\n"), "head preserved");
    assert!(out.contains("attempt 1: gate boom"), "block substituted");
    assert!(out.contains("\nFoot\n"), "foot preserved after the block");
    assert!(!out.contains("{{PREVIOUS_ERROR}}"), "no token may leak");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
// spec: lifecycle/prompt-rendering#first-attempt-has-no-history-block
fn render_prompt_previous_error_renders_empty_on_first_attempt() {
    let task = crate::config::Task {
        id: "P2".into(),
        title: "first try".into(),
        scope: vec!["src/lib.rs".into()],
        accept: Some("true".into()),
        ..Default::default()
    };
    let dir = std::env::temp_dir().join(format!("af-prev-none-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let tpl = dir.join("tpl.md");
    std::fs::write(&tpl, "Head\n{{PREVIOUS_ERROR}}\nFoot\n").unwrap();
    // Attempt 1: no failure block at all (None).
    let out = render_prompt(
        &settings_with_prompt_file(tpl),
        &task,
        &worker(None),
        None,
        1,
        3,
    );
    assert!(
        !out.contains("{{PREVIOUS_ERROR}}"),
        "token renders empty on attempt 1"
    );
    assert!(!out.contains("Previous attempts"), "no history block");
    assert!(out.contains("Head\n\nFoot\n") || out.contains("Head") && out.contains("Foot"));
    let _ = std::fs::remove_dir_all(&dir);
}

// --- gate_error_tail (A: receipt tail) ---

#[test]
// spec: state/cost-receipts#gate-failure-receipts-carry-the-failing-tail
fn gate_error_tail_returns_last_line_of_gate_output() {
    let banner = "warning: ".to_string() + &"x".repeat(120) + "\n" + "warning: " + &"y".repeat(120);
    let combined = format!("{banner}\nYAML-FAIL k8s/openedusuite/deploy-drawio.yaml");
    let err = format!("acceptance gate failed (exit 1): {}", combined);
    let tail = gate_error_tail(&err).expect("gate failure");
    assert!(
        tail.starts_with("acceptance gate failed (exit 1):"),
        "prefix preserved: {tail}"
    );
    assert!(
        tail.ends_with("YAML-FAIL k8s/openedusuite/deploy-drawio.yaml"),
        "tail is the last line, not the banner: {tail}"
    );
    assert!(!tail.contains("warning: xxxxx"), "banner dropped");
}

#[test]
// spec: state/cost-receipts#gate-failure-receipts-carry-the-failing-tail
fn gate_error_tail_folds_to_200_chars_on_line_boundaries() {
    let line = "x".repeat(80);
    let combined = format!("{line}\n{line}\n{line}\nYAML-FAIL final");
    let err = format!("acceptance gate failed (exit 1): {}", combined);
    let tail = gate_error_tail(&err).expect("gate failure");
    let body = tail
        .strip_prefix("acceptance gate failed (exit 1): ")
        .unwrap();
    assert!(
        body.chars().count() <= 200,
        "body ≤200 chars: {}",
        body.chars().count()
    );
    assert!(
        body.starts_with('x'),
        "folded to a line boundary, not mid-line"
    );
    assert!(body.ends_with("YAML-FAIL final"), "last line preserved");
}

#[test]
// spec: state/cost-receipts#silent-gate-failure-names-the-missing-output
fn gate_error_tail_returns_marker_for_empty_output() {
    let err = "acceptance gate failed (exit 1):";
    let tail = gate_error_tail(err).expect("gate failure");
    assert_eq!(
        tail,
        "acceptance gate failed (exit 1): (gate produced no output; exit 1)"
    );
}

// SI-SILENT-GATE: a silent gate's reason carries the VERBATIM accept
// command, so an operator can see the command that produced the verdict
// (r1 SI-DOCS: four attempts burned on a mangled accept nobody could
// see). The receipt reason, the retry prompt tail and the classification
// all derive from the same string, so each is pinned below.
#[test]
fn silent_gate_reason_carries_the_verbatim_accept() {
    let reason = gate_failure_reason(Some("make docs | grep -q DOCS-OK"), Some(1), "", "");
    assert_eq!(
            reason,
            "acceptance gate failed (exit 1): (gate produced no output; exit 1); accept command: make docs | grep -q DOCS-OK",
            "the marker stays, the verbatim command is appended"
        );
    // The retry-prompt tail reproduces the accept verbatim too (short
    // enough that no fold is involved).
    assert_eq!(
        gate_error_tail(&reason).as_deref(),
        Some(reason.as_str()),
        "the tail round-trips the echo"
    );
    // A gate killed without a status renders `exit -` in BOTH places.
    let killed = gate_failure_reason(Some("gate.sh"), None, "", "");
    assert_eq!(
            killed,
            "acceptance gate failed (exit -): (gate produced no output; exit -); accept command: gate.sh"
        );
}

#[test]
fn non_silent_gate_reason_is_byte_identical_to_history() {
    // A gate that spoke is the verdict: no accept echo, no garnish.
    let reason = gate_failure_reason(
        Some("cargo test"),
        Some(3),
        "error[E0425]: cannot find value `x`",
        "",
    );
    assert_eq!(
        reason,
        "acceptance gate failed (exit 3): error[E0425]: cannot find value `x`"
    );
    // The kept-suffix metadata still rides the reason.
    let kept = gate_failure_reason(
        Some("cargo test"),
        Some(1),
        "boom",
        "; work kept on branch tf/T1-3",
    );
    assert_eq!(
        kept,
        "acceptance gate failed (exit 1): boom; work kept on branch tf/T1-3"
    );
    // …and the tail strips the kept suffix exactly as before.
    assert_eq!(
        gate_error_tail(&kept).as_deref(),
        Some("acceptance gate failed (exit 1): boom"),
        "kept suffix stripped, no accept echo on a loud gate"
    );
}

#[test]
fn silent_gate_reason_truncates_a_very_long_accept() {
    let accept = format!("grep -q {}", "x".repeat(500));
    let reason = gate_failure_reason(Some(&accept), Some(1), "", "");
    let body = reason
        .strip_prefix("acceptance gate failed (exit 1): ")
        .expect("gate reason shape");
    assert!(
        body.starts_with("(gate produced no output; exit 1); accept command: "),
        "marker first: {body}"
    );
    assert!(
        body.ends_with("…(truncated)"),
        "the cut is announced: {body}"
    );
    let cap = "(gate produced no output; exit 1)".len()
        + ACCEPT_ECHO_MARKER.len()
        + ACCEPT_ECHO_MAX_CHARS
        + "…(truncated)".len();
    assert!(
        body.len() <= cap,
        "echo bounded ({} ≤ {cap}): {body}",
        body.len()
    );
    // The bounded echo survives the tail fold UNfolded, so the retry
    // prompt shows the same command the receipt shows.
    assert_eq!(
        gate_error_tail(&reason).as_deref(),
        Some(reason.as_str()),
        "no second truncation in the tail"
    );
    // Multi-byte accepts cut on a char boundary, never mid-codepoint.
    let wide = format!("grep -q {}", "é".repeat(ACCEPT_ECHO_MAX_CHARS + 5));
    let cut = truncate_accept_echo(&wide);
    assert_eq!(
        cut.chars().count(),
        ACCEPT_ECHO_MAX_CHARS + "…(truncated)".chars().count()
    );
    assert!(cut.ends_with("…(truncated)"));
}

#[test]
fn a_silent_gate_stays_a_verdict_even_when_the_accept_names_a_host_fault() {
    // The echo is operator config, not gate output: a gate that greps a
    // build log FOR host-fault strings must not have its own silent
    // verdict flipped to infra by its own text. Classification semantics
    // are locked (af-evidence EV-5-DOCS).
    let reason = gate_failure_reason(
        Some("! grep -q \"command not found\" build.log"),
        Some(1),
        "",
        "",
    );
    assert!(
        reason.contains("accept command: ! grep -q \"command not found\" build.log"),
        "verbatim echo present: {reason}"
    );
    assert_eq!(classify_failure(&reason), "agent", "still a real verdict");
    assert!(
        !gate_infra_failure_or_none(&reason),
        "no budget credit for a silent verdict"
    );
    // A quiet grep -q-only gate (the af-evidence shape) classifies
    // `agent` with the echo in place.
    let grep_only = gate_failure_reason(Some("make test | grep -q ALL-PASS"), Some(1), "", "");
    assert_eq!(classify_failure(&grep_only), "agent");
    assert_eq!(FailureClass::of(&grep_only), FailureClass::Agent);
}

#[test]
fn gate_error_tail_returns_none_for_non_gate() {
    assert!(gate_error_tail("harness: turn cap 16 reached").is_none());
    assert!(gate_error_tail("provider error: 429 rate limit").is_none());
    assert!(gate_error_tail("").is_none());
}

#[test]
fn gate_error_tail_strips_work_kept_suffix() {
    let combined = "YAML-FAIL k8s/openedusuite/deploy-drawio.yaml";
    let err = format!(
        "acceptance gate failed (exit 1): {}; work kept on branch tf/T1-3",
        combined
    );
    let tail = gate_error_tail(&err).expect("gate failure");
    assert!(
        tail.ends_with("YAML-FAIL k8s/openedusuite/deploy-drawio.yaml"),
        "kept suffix stripped, tail is the gate output: {tail}"
    );
    assert!(
        !tail.contains("work kept on branch"),
        "kept suffix not in tail"
    );
}

#[test]
// spec: state/cost-receipts#gate-failure-receipts-carry-the-failing-tail
fn gate_error_tail_preserves_exit_code_dash() {
    let err = "acceptance gate failed (exit -): something went wrong";
    let tail = gate_error_tail(err).expect("gate failure");
    assert!(
        tail.starts_with("acceptance gate failed (exit -):"),
        "dash exit code preserved: {tail}"
    );
}

// ── spec: worker-context-memory-mcp — attempt facts / CONFLICT / MEMORY ──

fn render_tpl(tpl: &str, context: Option<&str>, mcp: Option<bool>) -> String {
    use std::sync::atomic::{AtomicU32, Ordering};
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let dir = std::env::temp_dir().join(format!(
        "af-ctxm-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("tpl.md");
    std::fs::write(&path, tpl).unwrap();
    let task = crate::config::Task {
        id: "CM1".into(),
        title: "context task".into(),
        scope: vec!["src/lib.rs".into()],
        accept: Some("true".into()),
        ..Default::default()
    };
    let mut w = worker(None);
    w.mcp = mcp;
    let out = render_prompt(&settings_with_prompt_file(path), &task, &w, context, 2, 4);
    let _ = std::fs::remove_dir_all(&dir);
    out
}

#[test]
// spec: lifecycle/prompt-rendering#attempt-facts-render-on-every-attempt
fn render_prompt_attempt_facts_substitute() {
    let out = render_tpl("A={{ATTEMPT}} M={{MAX_ATTEMPTS}}\n", None, None);
    assert!(
        out.contains("A=2 M=4"),
        "attempt facts substituted: {out:?}"
    );
    assert!(!out.contains("{{"), "no token leaks: {out:?}");
}

#[test]
// spec: lifecycle/prompt-rendering#conflict-guidance-only-for-merge-conflict-retries
fn render_prompt_conflict_section_only_for_conflict_retries() {
    let tpl = "{{#CONFLICT}}REBASE-NOW{{/CONFLICT}}\n";
    let first = render_tpl(tpl, None, None);
    assert!(!first.contains("REBASE-NOW"), "first attempt drops section");
    let gate_fail = render_tpl(
        tpl,
        Some("- attempt 1: acceptance gate failed (exit 1): boom\n"),
        None,
    );
    assert!(
        !gate_fail.contains("REBASE-NOW"),
        "gate-failure retry drops section"
    );
    let conflict = render_tpl(
        tpl,
        Some("- attempt 1: merge of tf/CM1 failed: CONFLICT (content): src/lib.rs\n"),
        None,
    );
    assert!(
        conflict.contains("REBASE-NOW"),
        "conflict retry keeps section"
    );
}

#[test]
// spec: lifecycle/prompt-rendering#memory-guidance-only-for-memory-enabled-workers
fn render_prompt_memory_section_gated_on_worker_mcp() {
    let tpl = "{{#MEMORY}}MEM-GUIDE{{/MEMORY}}\n";
    assert!(
        render_tpl(tpl, None, Some(true)).contains("MEM-GUIDE"),
        "mcp:true renders"
    );
    assert!(
        !render_tpl(tpl, None, None).contains("MEM-GUIDE"),
        "absent drops"
    );
    assert!(
        !render_tpl(tpl, None, Some(false)).contains("MEM-GUIDE"),
        "false drops"
    );
}

#[test]
// spec: lifecycle/prompt-rendering#memory-guidance-only-for-memory-enabled-workers
fn shipped_worker_md_renders_all_conditionals_both_states() {
    // The shipped template must render clean in every state: no
    // conditional markers leak, and the MEMORY section appears only
    // for mcp-enabled workers.
    let task = crate::config::Task {
        id: "CM2".into(),
        title: "shipped template".into(),
        scope: vec!["src/lib.rs".into()],
        accept: Some("true".into()),
        ..Default::default()
    };
    let dir = std::env::temp_dir().join(format!("af-shipped-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let conflict_ctx = "\n## Previous attempts\n- attempt 1: merge of tf/CM2 failed: CONFLICT (content): src/lib.rs\n";
    for (mcp, ctx) in [
        (None, None),
        (None, Some(conflict_ctx)),
        (Some(true), None),
        (Some(false), Some(conflict_ctx)),
    ] {
        let mut w = worker(None);
        w.mcp = mcp;
        let out = render_prompt(
            &settings_with_prompt_file(PathBuf::from("prompts/worker.md")),
            &task,
            &w,
            ctx,
            1,
            3,
        );
        assert!(!out.contains("{{"), "no marker leak (mcp={mcp:?}): {out:?}");
        assert_eq!(
            out.contains("memory_search"),
            mcp == Some(true),
            "memory guidance gating"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}
