//! Remote-worker host side: `af remote-work`.
//!
//! The orchestrator (a separate `af` process on another machine) dispatches a
//! task here over ssh: the prompt is piped on stdin, the args carry everything
//! the agent loop needs. This command:
//!   1. fetches the base ref from the exchange remote and points the attempt
//!      branch at it, then checks that branch out in a worktree
//!   2. runs the builtin agent loop (`harness::run`) — the same function the
//!      orchestrator runs for local native workers
//!   3. commits the work and pushes the branch to the exchange remote
//!   4. emits `REMOTE_VERDICT:{json}` on STDERR (stdout stays the agent's own
//!      stream, which the orchestrator tees into the task log)
//!
//! The orchestrator then fetches the branch back into its own worktree and
//! runs the acceptance gate + merge LOCALLY — the host does not need the gate
//! toolchain (node, trunk, playwright). That is what lets a cargo-only box be
//! a second dev host.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Default)]
struct Opts {
    task: String,
    branch: String,
    base: String,
    exchange: String,
    api_base: String,
    api_key_env: String,
    model: String,
    max_turns: u32,
    timeout_s: u64,
    readonly: bool,
    scope: Vec<String>,
    repo: String,
}

impl Opts {
    fn parse() -> Self {
        let args: Vec<String> = std::env::args().collect();
        let idx = args
            .iter()
            .position(|a| a.as_str() == "remote-work")
            .unwrap_or(0);
        let rest: Vec<String> = args[idx + 1..].to_vec();
        let mut o = Opts {
            exchange: String::new(),
            max_turns: 32,
            timeout_s: 5400,
            ..Default::default()
        };
        let mut i = 0;
        while i < rest.len() {
            match rest[i].as_str() {
                "--task" => {
                    i += 1;
                    o.task = rest.get(i).cloned().unwrap_or_default();
                }
                "--branch" => {
                    i += 1;
                    o.branch = rest.get(i).cloned().unwrap_or_default();
                }
                "--base" => {
                    i += 1;
                    o.base = rest.get(i).cloned().unwrap_or_default();
                }
                "--exchange" => {
                    i += 1;
                    o.exchange = rest.get(i).cloned().unwrap_or_default();
                }
                "--api-base" => {
                    i += 1;
                    o.api_base = rest.get(i).cloned().unwrap_or_default();
                }
                "--api-key-env" => {
                    i += 1;
                    o.api_key_env = rest.get(i).cloned().unwrap_or_default();
                }
                "--model" => {
                    i += 1;
                    o.model = rest.get(i).cloned().unwrap_or_default();
                }
                "--max-turns" => {
                    i += 1;
                    o.max_turns = rest.get(i).and_then(|s| s.parse().ok()).unwrap_or(32);
                }
                "--timeout" => {
                    i += 1;
                    o.timeout_s = rest.get(i).and_then(|s| s.parse().ok()).unwrap_or(5400);
                }
                "--readonly" => {
                    o.readonly = true;
                }
                "--scope" => {
                    i += 1;
                    if let Some(s) = rest.get(i) {
                        o.scope.push(s.clone());
                    }
                }
                "--repo" => {
                    i += 1;
                    o.repo = rest.get(i).cloned().unwrap_or_else(|| ".".into());
                }
                _ => {}
            }
            i += 1;
        }
        o
    }
}

fn git(cwd: &Path, args: &[&str]) -> (bool, String) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output();
    match out {
        Ok(o) => (
            o.status.success(),
            String::from_utf8_lossy(&o.stderr).to_string(),
        ),
        Err(e) => (false, e.to_string()),
    }
}

fn fail(detail: &str) -> ! {
    eprintln!(
        "REMOTE_VERDICT:{}",
        serde_json::json!({ "ok": false, "detail": detail })
    );
    std::process::exit(1);
}

/// Host-side entry point: `af remote-work ...`
pub fn run() -> ExitCode {
    let o = Opts::parse();
    let required: [(&str, &str); 7] = [
        ("--task", o.task.as_str()),
        ("--branch", o.branch.as_str()),
        ("--base", o.base.as_str()),
        ("--exchange", o.exchange.as_str()),
        ("--api-base", o.api_base.as_str()),
        ("--model", o.model.as_str()),
        ("--repo", o.repo.as_str()),
    ];
    for (name, v) in required {
        if v.is_empty() {
            fail(&format!("{name} is required"));
        }
    }

    // The prompt arrives on stdin (the orchestrator pipes it over ssh).
    let mut prompt = String::new();
    if std::io::stdin().read_to_string(&mut prompt).is_err() || prompt.trim().is_empty() {
        fail("empty prompt on stdin");
    }

    let repo = PathBuf::from(&o.repo);
    if !crate::worktree::is_repo(&repo) {
        fail(&format!("{} is not a git repository", repo.display()));
    }

    // The base travels via the exchange remote: fetch it and point the attempt
    // branch at the base tip (replacing any stale branch from a prior attempt).
    if !git(&repo, &["fetch", &o.exchange, &o.base]).0 {
        fail(&format!("git fetch {} {} failed", o.exchange, o.base));
    }
    let _ = git(&repo, &["branch", "-D", &o.branch]); // best-effort: may not exist
    let (ok_set, set_err) = git(
        &repo,
        &[
            "branch",
            "-f",
            &o.branch,
            &format!("{}/{}", o.exchange, o.base),
        ],
    );
    if !ok_set {
        fail(&format!(
            "point attempt branch at base: {}",
            set_err.lines().next().unwrap_or("")
        ));
    }

    // Check the attempt branch out in a fresh worktree at the exact branch tip
    // (worktree::create would drop the branch, so use git worktree add directly).
    let wt_root = repo.join(".af-wt");
    let _ = std::fs::create_dir_all(&wt_root);
    let wt_path = wt_root.join(&o.task);
    let _ = std::fs::remove_dir_all(&wt_path); // stale from a crashed prior attempt
    let (ok_add, add_err) = git(
        &repo,
        &[
            "worktree",
            "add",
            "--force",
            &wt_path.to_string_lossy(),
            &o.branch,
        ],
    );
    if !ok_add {
        fail(&format!(
            "worktree add: {}",
            add_err.lines().next().unwrap_or("")
        ));
    }
    let wt = crate::worktree::Worktree {
        path: wt_path,
        branch: o.branch.clone(),
    };

    let worker = crate::config::Worker {
        name: "remote-agent".into(),
        provider: "litellm".into(),
        model: o.model,
        api_base: Some(o.api_base),
        api_key_env: if o.api_key_env.is_empty() {
            None
        } else {
            Some(o.api_key_env)
        },
        enabled: true,
        cli: "builtin".into(),
        command: None,
        output: "text".into(),
        continuation: true,
        args: vec![],
        params_b: None,
        price_per_mtok_usd: None,
        max_turns: Some(o.max_turns),
        max_attempts: None,
        max_in_flight: 0,
        mcp: None,
        host: None,
        host_repo: None,
        exchange_remote: None,
        host_api_base: None,
        ssh_cmd: None,
        host_af: None,
    };

    // The agent loop reads only these Settings; gate/merge/director are
    // orchestrator-side and deliberately absent on the host.
    let st = crate::config::Settings {
        repo_dir: repo.clone(),
        worktree_root: wt_root,
        branch_prefix: "af".into(),
        agent_timeout_s: o.timeout_s,
        agent_max_turns: o.max_turns,
        ..Default::default()
    };

    let log = |s: &str| eprintln!("[agent] {s}");
    let out = crate::harness::run(
        &worker,
        &prompt,
        &wt.path,
        &st,
        Some(o.max_turns),
        &o.scope,
        o.readonly,
        &log,
        // The remote session's home is the wrapper's business (the
        // hermetic-HOME discipline); af does not inject a local scratch home
        // across ssh (spec: lifecycle/remote-agent-trust-boundary).
        None,
    );
    eprintln!(
        "remote-work: stop={:?} turns={} tokens={} error={:?}",
        out.stop, out.turns, out.total_tokens, out.error
    );

    // Commit the work so the push carries it (the orchestrator normally
    // commits; the host must, because the branch has to be durable on the
    // exchange remote before the worktree is cleaned up).
    let wt_str = wt.path.to_string_lossy().into_owned();
    let (ok_add, _) = git(&repo, &["-C", &wt_str, "add", "-A"]);
    if ok_add {
        let (ok_c, c_err) = git(
            &repo,
            &[
                "-C",
                &wt_str,
                "commit",
                "-q",
                "-m",
                &format!("af: {} (remote host)", o.task),
            ],
        );
        if !ok_c && !c_err.contains("nothing to commit") {
            eprintln!(
                "remote-work: commit warning: {}",
                c_err.lines().next().unwrap_or("")
            );
        }
    }

    // Push the attempt branch to the exchange remote (the orchestrator
    // fetches it back into its own worktree before the local gate). --force:
    // a prior attempt of the same task may have pushed this branch, and the
    // attempt branch is owned by its attempts - never merge remote history in.
    let (ok_push, push_err) = git(
        &repo,
        &[
            "push",
            "--force",
            &o.exchange,
            &format!("{}:{}", o.branch, o.branch),
        ],
    );
    crate::worktree::remove(&repo, &wt);
    if !ok_push {
        let why = push_err
            .lines()
            .find(|l| l.starts_with("error:"))
            .map(str::to_string)
            .or_else(|| {
                push_err
                    .lines()
                    .rev()
                    .find(|l| !l.trim().is_empty() && !l.starts_with("To "))
                    .map(str::to_string)
            })
            .unwrap_or_else(|| "unknown push error".into());
        fail(&format!("push {} to {}: {}", o.branch, o.exchange, why));
    }

    if matches!(
        out.stop,
        crate::harness::Stop::Normal | crate::harness::Stop::TurnCap
    ) {
        eprintln!(
            "REMOTE_VERDICT:{}",
            serde_json::json!({
                "ok": true,
                "pushed": true,
                "stop": format!("{:?}", out.stop),
                "turns": out.turns,
                "total_tokens": out.total_tokens,
                "prompt_tokens": out.prompt_tokens,
                "completion_tokens": out.completion_tokens,
                "error": out.error,
            })
        );
    } else {
        // The branch was pushed anyway: a turn-capped/timed-out agent may have
        // landed real work the local gate should judge. ok=false tells the
        // orchestrator the loop did not finish cleanly.
        eprintln!(
            "REMOTE_VERDICT:{}",
            serde_json::json!({
                "ok": false, "pushed": true,
                "stop": format!("{:?}", out.stop),
                "turns": out.turns,
                "total_tokens": out.total_tokens,
                "error": out.error,
            })
        );
    }
    ExitCode::SUCCESS
}
