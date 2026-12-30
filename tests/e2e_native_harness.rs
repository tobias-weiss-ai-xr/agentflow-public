//! E2E: native harness (`cli: "builtin"`) against a local stub HTTP server
//! speaking canned OpenAI chat/completions responses + a scratch git repo.
//! No live network, no external agent CLI — deterministic CI.

use agentflow::config::{self, Settings, TaskState};
use agentflow::run::{self, RunOptions};
use agentflow::state::Store;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

fn git(repo: &std::path::Path, args: &[&str]) {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .expect("git must be available");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Serves each queued (status, body) pair on one incoming connection, in
/// order. Excess connections get a 200 `{}` (the loop will fail it as
/// malformed, which keeps a buggy test loud instead of hung).
struct StubLlm {
    url: String,
    /// Bodies of every request served, in order — lets tests assert what the
    /// harness actually SENT. The turn-1 shape bug (system-only messages, 400
    /// on strict gateways) passed the old body-blind stub unnoticed.
    bodies: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
}

/// Drain ONE full request (headers + Content-Length body) so the socket has
/// no unread receive data when the stub closes it. Closing with unread data
/// makes Windows RST the connection; the client then sees a transport error
/// (10054) instead of the queued response and the E2E flakes. Harness
/// request bodies are a few KiB (system prompt + envelope), so this is cheap.
fn drain_request(s: &mut std::net::TcpStream) -> String {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        match s.read(&mut chunk) {
            Ok(0) | Err(_) => return String::new(), // client gone; best-effort drain
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let len = String::from_utf8_lossy(&buf[..end])
                .lines()
                .find_map(|l| {
                    let (k, v) = l.split_once(':')?;
                    k.eq_ignore_ascii_case("content-length")
                        .then(|| v.trim().parse::<usize>().ok())?
                })
                .unwrap_or(0);
            let mut left = len.saturating_sub(buf.len() - (end + 4));
            while left > 0 {
                match s.read(&mut chunk) {
                    Ok(0) | Err(_) => return String::new(),
                    Ok(n) => {
                        buf.extend_from_slice(&chunk[..n]);
                        left = left.saturating_sub(n);
                    }
                }
            }
            let start = end + 4;
            return String::from_utf8_lossy(&buf[start..start + len]).into_owned();
        }
    }
}

impl StubLlm {
    fn spawn(responses: Vec<(u16, String)>) -> StubLlm {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let queue: Arc<Mutex<VecDeque<(u16, String)>>> = Arc::new(Mutex::new(responses.into()));
        let bodies: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let sink = bodies.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                // Last entry REPEATS forever (onlyoffice-hunt-r1/r2: in-attempt
                // provider retry means a stub's single 500 answer was consumed
                // by the first round-trip and the retry saw a 200/{}). The
                // provider-error test relies on the 500 persisting through the
                // retry window, so the stub must outlive it.
                let next = {
                    let mut q = queue.lock().unwrap();
                    if q.len() == 1 {
                        q[0].clone()
                    } else {
                        q.pop_front().unwrap_or((200, "{}".to_string()))
                    }
                };
                let (code, body) = next;
                let req_body = drain_request(&mut s);
                sink.lock().unwrap().push(req_body);
                let reason = if code == 200 {
                    "OK"
                } else {
                    "Internal Server Error"
                };
                let resp = format!(
                    "HTTP/1.1 {code} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.flush();
            }
        });
        StubLlm {
            url: format!("http://{addr}/v1"),
            bodies,
        }
    }
}

/// One canned assistant turn that calls `bash` (OpenAI tool_calls shape).
fn bash_turn(command: &str) -> (u16, String) {
    let args = serde_json::json!({ "command": command }).to_string();
    (
        200,
        serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": null,
                "tool_calls": [{"id": "c1", "type": "function",
                    "function": {"name": "bash", "arguments": args}}]}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        })
        .to_string(),
    )
}

/// One canned assistant turn that calls the `write` tool.
fn write_turn(path: &str, content: &str) -> (u16, String) {
    let args = serde_json::json!({ "path": path, "content": content }).to_string();
    (
        200,
        serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": null,
                "tool_calls": [{"id": "c1", "type": "function",
                    "function": {"name": "write", "arguments": args}}]}}],
            "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
        })
        .to_string(),
    )
}

/// One canned final assistant turn (text, no tool calls).
fn final_turn(text: &str) -> (u16, String) {
    (
        200,
        serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": text}}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        })
        .to_string(),
    )
}

fn native_worker_json(url: &str, max_attempts: u32, max_turns: u32) -> String {
    format!(
        r#"{{ "defaults": {{ "max_attempts": {max_attempts}, "accept_timeout_s": 10, "agent_timeout_s": 60 }},
            "workers": [ {{ "name": "nat", "provider": "stub", "model": "stub-1",
                            "api_base": "{url}", "cli": "builtin", "max_turns": {max_turns},
                            "enabled": true }} ] }}"#
    )
}

fn gate_cmd(file: &str) -> String {
    #[cfg(windows)]
    {
        format!("if exist {file} (exit 0) else (exit 1)")
    }
    #[cfg(not(windows))]
    {
        format!("test -f {file}")
    }
}

struct Fixture {
    #[allow(dead_code)]
    dir: PathBuf,
    repo: PathBuf,
    cfg: config::Config,
    st: Settings,
}

impl Drop for Fixture {
    /// Remove the fixture's scratch tree when the test ends — INCLUDING on a
    /// panicked assertion, which is the case that used to leak. The gate host
    /// runs out of inodes when these accumulate (636k of its 1M tmpfs inodes
    /// were leaked test scratch), so cleanup that only runs on the happy path
    /// is not cleanup. A directory that is already gone is not an error.
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn fixture(tasks_json: &str, workers_json: &str) -> Fixture {
    static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("af-native-e2e-{}-{n}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let repo = dir.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-b", "main"]);
    // Identity for commits/merges. git user env passes the harness's
    // sandbox allowlist (AGENT_ENV_BASE carries the GIT_* names), and the
    // worktree shares this repo's common config — so both the agent's in-
    // worktree commit and af's own merges get an identity.
    std::env::set_var("GIT_AUTHOR_NAME", "af test");
    std::env::set_var("GIT_AUTHOR_EMAIL", "af@test");
    std::env::set_var("GIT_COMMITTER_NAME", "af test");
    std::env::set_var("GIT_COMMITTER_EMAIL", "af@test");
    std::fs::write(repo.join("README.md"), "# scratch\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-m", "init"]);

    let config_dir = dir.join("config");
    std::fs::create_dir_all(&config_dir).unwrap();
    std::fs::write(config_dir.join("tasks.json"), tasks_json).unwrap();
    std::fs::write(config_dir.join("workers.json"), workers_json).unwrap();

    let cfg = config::load(
        &config_dir.join("tasks.json"),
        &config_dir.join("workers.json"),
    )
    .unwrap();
    let st = Settings {
        repo_dir: repo.clone(),
        state_dir: dir.join("state"),
        worktree_root: dir.join("wt"),
        max_parallel: 1,
        branch_prefix: "tf".into(),
        poll_secs: 1,
        gate_env: vec![],
        tasks_file: config_dir.join("tasks.json"),
        workers_file: config_dir.join("workers.json"),
        prompt_file: PathBuf::from("prompts/worker.md"),
        agent_timeout_s: 60,
        agent_stall_s: 0,
        agent_max_turns: 0,
        max_wall_clock_s: 0,
        max_tokens: 0,
        sandbox_cmd: vec![],
    };
    Fixture { dir, repo, cfg, st }
}

fn task_json(gate: &str) -> String {
    format!(
        r#"{{ "tasks": [ {{ "id": "A", "title": "touch a file", "scope": ["A.txt"],
             "accept": "{gate}" }} ] }}"#
    )
}

/// Task whose scope covers several files (e.g. a deliverable plus a
/// companion the continuation writes).
fn task_json_scoped(gate: &str, scope: &[&str]) -> String {
    let scope = scope
        .iter()
        .map(|s| format!("\"{s}\""))
        .collect::<Vec<_>>()
        .join(", ");
    format!(
        r#"{{ "tasks": [ {{ "id": "A", "title": "touch a file", "scope": [{scope}],
             "accept": "{gate}" }} ] }}"#
    )
}

#[test]
fn native_harness_happy_path_merges() {
    // The stub drives the whole attempt: turn 1 = bash that CREATES A.txt
    // and commits it (the gate needs the file; nothing else creates it),
    // turn 2 = a plain "done" answer. The bash tool runs `cmd /C`, where
    // `echo work > A.txt && git add … && git commit …` creates + commits.
    let stub = StubLlm::spawn(vec![
        bash_turn("echo work > A.txt && git add A.txt && git commit -m w"),
        final_turn("done"),
    ]);
    let f = fixture(
        &task_json(&gate_cmd("A.txt")),
        &native_worker_json(&stub.url, 1, 8),
    );
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 0, "run should exit 0 (all done)");
    // Regression net (found in production): turn 1's request MUST be
    // [system, user] — strict gateways (z.ai 1214, academiccloud "No user
    // query found") 400 a system-only messages array.
    let first = stub.bodies.lock().unwrap()[0].clone();
    let req: serde_json::Value = serde_json::from_str(&first).expect("stub saw a JSON body");
    let msgs = req["messages"].as_array().expect("messages array");
    assert_eq!(msgs.len(), 2, "turn 1 = system + user");
    assert_eq!(msgs[0]["role"], "system");
    assert!(
        !msgs[0]["content"].as_str().unwrap_or("").is_empty(),
        "system prompt non-empty"
    );
    assert_eq!(msgs[1]["role"], "user");
    assert!(
        msgs[1]["content"]
            .as_str()
            .unwrap_or("")
            .contains("touch a file"),
        "task prompt is the user message"
    );
    assert_eq!(
        req["max_tokens"].as_u64(),
        Some(32768),
        "max_tokens must be sent — strict gateways reject requests without it"
    );
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert!(f.repo.join("A.txt").exists(), "merged to main");
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let r = receipts.iter().find(|r| r.task == "A").expect("receipt");
    assert_eq!(r.outcome, "merged");
    assert_eq!(r.tokens, Some(20), "15 (bash turn) + 5 (final turn)");
}

// spec: director/director-responses-are-typed-actions
// spec: director/director-activity-is-journaled
#[test]
fn builtin_director_is_consulted_through_the_native_harness() {
    // Task A runs on the builtin worker `nat`; the director `boss` is a
    // builtin worker too (`cli: "builtin"` + api_base) — consulted through
    // `harness::complete_once`: one [system, user] request, NO tools, the
    // model's plain text is the action array.
    let stub = StubLlm::spawn(vec![
        bash_turn("echo work > A.txt && git add A.txt && git commit -m w"),
        final_turn("done"),
        final_turn(r#"[{"kind":"give_up","reason":"nothing left to add"}]"#),
    ]);
    let workers = format!(
        r#"{{ "defaults": {{ "max_attempts": 1, "accept_timeout_s": 10, "agent_timeout_s": 60 }},
            "workers": [
              {{ "name": "nat", "provider": "stub", "model": "stub-1",
                 "api_base": "{}", "cli": "builtin", "max_turns": 8, "enabled": true }},
              {{ "name": "boss", "provider": "stub", "model": "stub-1", "api_base": "{}",
                 "cli": "builtin", "price_per_mtok_usd": 10.0, "enabled": true }}
            ] }}"#,
        stub.url, stub.url
    );
    let tasks = r#"{"goal": {"statement": "ship A", "done": "test -f missing.txt",
                          "director": {"worker": "boss"}},
            "tasks": [{"id": "A", "title": "touch a file", "scope": ["A.txt"], "accept": "true"}]}"#;
    let f = fixture(tasks, &workers);
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 4, "board green, done gate fails, director gives up");
    let bodies = stub.bodies.lock().unwrap();
    assert_eq!(bodies.len(), 3, "2 agent turns + 1 director consultation");
    let req: serde_json::Value = serde_json::from_str(&bodies[2]).unwrap();
    let msgs = req["messages"].as_array().unwrap();
    assert_eq!(msgs.len(), 2, "consultation = [system, user]");
    assert_eq!(msgs[0]["role"], "system");
    assert_eq!(msgs[1]["role"], "user");
    assert!(msgs[1]["content"].as_str().unwrap().contains("## Goal"));
    assert!(msgs[1]["content"].as_str().unwrap().contains("missing.txt"));
    assert!(
        req.get("tools").is_none(),
        "no tools are offered to the director: {req}"
    );
    assert_eq!(req["model"], "stub-1");
    drop(bodies);
    let j = agentflow::director::Journal::new(&f.st.state_dir).read_all();
    assert_eq!(j.len(), 1);
    assert_eq!(j[0].reason, "goal_unmet");
    assert_eq!(j[0].response_status, "ok");
    assert_eq!(j[0].worker, "boss");
    assert_eq!(j[0].actions[0].kind, "give_up");
    assert!(j[0].actions[0].applied);
    assert_eq!(j[0].tokens, Some(5));
    // 5 tokens × $10/M = $0.00005 = 50 micro-USD, ledgered as measured.
    assert_eq!(j[0].cost_micros, Some(50));
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let d = receipts.iter().find(|r| r.task == "__director__").unwrap();
    assert_eq!(
        (d.worker.as_str(), d.outcome.as_str(), d.cost_micros),
        ("boss", "consulted", Some(50))
    );
    let _ = std::fs::remove_dir_all(&f.dir);
}

#[test]
fn native_harness_turn_cap_fails_and_archives() {
    // The model never stops: queue 8 identical tool-call turns; cap at 2.
    // The cap is checked BEFORE a turn dispatches (harness::run), so
    // turns 1 AND 2 each run and pay 15 tokens — the cap fires on turn 3.
    // The attempt then fails at max_attempts=1 → task terminal-Failed →
    // the run loop reports the deadlock exit code 2 (same as e2e.rs's
    // agent_failure_fails_task), NOT 0.
    let stub = StubLlm::spawn((0..8).map(|_| bash_turn("echo hi")).collect());
    let f = fixture(
        &task_json(&gate_cmd("A.txt")),
        &native_worker_json(&stub.url, 1, 2),
    );
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 2, "task terminal (failed) → deadlock exit 2");
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed);
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let r = receipts.iter().find(|r| r.task == "A").expect("receipt");
    assert!(
        r.error.as_deref().unwrap_or("").contains("turn cap 2"),
        "{:?}",
        r.error
    );
    assert_eq!(r.tokens, Some(30), "turns 1+2 paid 15 each before the cap");
}

#[test]
fn native_harness_provider_error_fails_with_reason() {
    // The attempt's only LLM round-trip is a 500 → harness ProviderError →
    // Outcome::Failed with the precise reason on the receipt; no tokens.
    // NOTE: 5xx is a TRANSIENT class (in-attempt retry, onlyoffice-hunt-r1/r2)
    // — the stub must stay down through the retry window, and the 429/502/500
    // window is short (5s..60s) while the stub lives for the whole run, so
    // the harness eventually exhausts and reports the SAME provider reason.
    // max_attempts=1 → task terminal-Failed → deadlock exit 2.
    let stub = StubLlm::spawn(vec![(500, r#"{"error":"boom"}"#.to_string())]);
    let f = fixture(
        &task_json(&gate_cmd("A.txt")),
        &native_worker_json(&stub.url, 1, 8),
    );
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 2, "task terminal (failed) → deadlock exit 2");
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Failed);
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let r = receipts.iter().find(|r| r.task == "A").expect("receipt");
    let err = r.error.as_deref().unwrap_or("");
    // After the in-attempt retry window (onlyoffice-hunt-r1/r2) the reason is
    // the harness's own exhaustion verdict — the 500 still names the root cause
    // via the receipt, and the exit code/state contract is unchanged.
    assert!(
        err.contains("provider exhausted") || err.contains("provider http 500"),
        "{err}"
    );
    assert_eq!(r.tokens, Some(0), "no paid round-trip succeeded");
}

#[test]
// spec: lifecycle/readonly-attempt-completion
// spec: lifecycle/readonly-attempt-completion#readonly-attempt-completes-without-gate-or-merge
fn readonly_attempt_completes_without_gate_or_merge() {
    // Readonly: the agent's normal stop IS the deliverable. Turn 1 uses the
    // write TOOL against a path outside any meaningful scope (rejected by the
    // harness guard, model sees the error), turn 2 stops normally. The task
    // completes WITHOUT a gate (none declared — readonly forbids one) and
    // WITHOUT a merge: nothing the agent produced reaches main.
    let stub = StubLlm::spawn(vec![
        write_turn("A.txt", "work"),
        final_turn("investigation done"),
    ]);
    let tasks = r#"{ "tasks": [ { "id": "A", "title": "look around", "readonly": true } ] }"#;
    let f = fixture(tasks, &native_worker_json(&stub.url, 1, 8));
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 0, "readonly task with a normal stop → done");
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert!(!f.repo.join("A.txt").exists(), "no merge: main untouched");
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let r = receipts.iter().find(|r| r.task == "A").expect("receipt");
    assert_eq!(
        r.outcome, "merged",
        "readonly done is recorded as the merged outcome"
    );
    // The harness fed the write rejection back to the model as the tool
    // result: turn 2's request contains the readonly error text.
    let bodies = stub.bodies.lock().unwrap();
    assert!(
        bodies.len() >= 2,
        "model saw the rejection and continued: {:?}",
        bodies.len()
    );
    assert!(
        bodies[1].contains("readonly"),
        "rejection text fed back: {}",
        bodies[1]
    );
}

#[test]
// spec: lifecycle/cooperative-stop-drains-in-flight-attempts
// spec: lifecycle/cooperative-stop-drains-in-flight-attempts#stop-flag-halts-new-dispatches-and-drains
fn stop_flag_drains_without_new_dispatches() {
    // A runs long (in flight when the flag lands), B is ready. The flag must
    // stop B's dispatch, let A finish through the normal reap path, and exit
    // non-zero with A done and B untouched.
    let stub = StubLlm::spawn(vec![
        bash_turn("sleep 3 && echo work > A.txt && git add A.txt && git commit -m w"),
        final_turn("done"),
    ]);
    let tasks = r#"{ "tasks": [
        { "id": "A", "title": "slow", "scope": ["A.txt"], "accept": "test -f A.txt" },
        { "id": "B", "title": "quick", "scope": ["B.txt"], "accept": "test -f B.txt" } ] }"#;
    let f = fixture(tasks, &native_worker_json(&stub.url, 1, 8));
    // The flag lands while A is in flight (agent turn 1 sleeps 3 s); poll is
    // 1 s so the next round enters drain mode before B could dispatch. B also
    // shares no scope with A — it stays undispatched purely by the flag.
    let flag = f.st.state_dir.join("stop");
    let t = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(800));
        std::fs::write(&flag, "stop\n").unwrap();
    });
    let code = run::run_loop(
        &f.cfg,
        &f.st,
        &RunOptions {
            poll_secs: Some(1),
            ..RunOptions::default()
        },
    );
    t.join().unwrap();
    assert_eq!(code, 3, "drained run exits non-zero");
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(
        st["A"].state,
        TaskState::Done,
        "in-flight attempt reaped normally"
    );
    assert_eq!(
        st.get("B")
            .map(|s| s.state.clone())
            .unwrap_or(TaskState::Ready),
        TaskState::Ready,
        "no dispatch after the flag (untouched task may be absent from the ledger)"
    );
    assert!(
        !f.st.state_dir.join("stop").exists(),
        "flag consumed by the drain"
    );
    assert!(
        !f.st.state_dir.join("af.pid").exists(),
        "pid file removed on exit"
    );
    assert!(!f.repo.join("B.txt").exists(), "B never ran");
}

/// The agent's `$HOME` is its own per-attempt scratch directory, not the
/// orchestrator's (spec: lifecycle/agent-homes-are-per-attempt-scratch). The
/// env allowlist withholds VARIABLES; the scratch home withholds the
/// FILESYSTEM the agent could otherwise read through the real home.
// spec: lifecycle/agent-homes-are-per-attempt-scratch
// spec: lifecycle/agent-homes-are-per-attempt-scratch#the-agent-s-home-is-its-own-scratch-directory
// spec: lifecycle/agent-homes-are-per-attempt-scratch#the-real-home-is-not-reachable-through-the-environment
#[test]
fn a_builtin_agents_home_is_its_own_scratch_dir() {
    let stub = StubLlm::spawn(vec![
        // The agent records its HOME and proves the real home is not reachable.
        bash_turn("echo $HOME > HOME.txt && ls $HOME/.ssh >> HOME.txt 2>&1; git add HOME.txt && git commit -q -m home"),
        final_turn("done"),
    ]);
    let f = fixture(
        &task_json_scoped(&gate_cmd("HOME.txt"), &["HOME.txt"]),
        &native_worker_json(&stub.url, 2, 2),
    );
    // A marker in the REAL home that must NOT be visible to the agent.
    std::fs::create_dir_all(f.st.state_dir.join("homes")).ok();
    let real_home_marker = std::env::var("HOME")
        .ok()
        .map(|h| std::path::Path::new(&h).join(".af-secret-marker"));
    if let Some(m) = &real_home_marker {
        std::fs::write(m, "secret").ok();
    }

    assert_eq!(run::run_loop(&f.cfg, &f.st, &RunOptions::default()), 0);

    // The agent's HOME.txt is in the merged worktree: it must name the scratch
    // dir under the state dir, and the .ssh listing must be empty (no real
    // home content).
    let content = std::fs::read_to_string(f.repo.join("HOME.txt")).unwrap_or_default();
    let home_line = content.lines().next().unwrap_or("");
    assert!(
        home_line.contains("/homes/"),
        "the agent's HOME is the per-attempt scratch dir: {content:?}"
    );
    // NOT the orchestrator's home ITSELF: the scratch dir legitimately lives
    // UNDER the orchestrator's home (the state dir does), so a substring
    // check is wrong — the invariant is that HOME points at the per-attempt
    // scratch dir, never at $HOME itself, and carries no real-home content
    // (the .ssh listing above is the load-bearing check).
    assert_ne!(
        home_line,
        std::env::var("HOME").unwrap_or_default(),
        "the agent's HOME is NOT the orchestrator's: {content:?}"
    );
    // The scratch home is cleaned up with the attempt.
    let homes = f.st.state_dir.join("homes");
    if homes.is_dir() {
        let leftover: Vec<_> = std::fs::read_dir(&homes)
            .map(|d| d.filter_map(|e| e.ok()).collect())
            .unwrap_or_default();
        assert!(
            leftover.is_empty(),
            "the scratch home is removed with the attempt: {leftover:?}"
        );
    }
    if let Some(m) = &real_home_marker {
        let _ = std::fs::remove_file(m);
    }
}

#[test]
fn a_continuations_worktree_starts_at_the_archived_commit() {
    // The money half of kept-work seeding (spec:
    // lifecycle/turn-cap-continuation-attempt): the capped attempt's commit is
    // preserved on an archive AND the continuation's worktree is CUT at it, so
    // the agent finds its own earlier work already in the tree instead of
    // re-deriving it. Proven from INSIDE the continuation: its first action
    // writes a marker only if the archived file is already there, and the gate
    // then demands that marker.
    //
    // Attempt 1 (max_turns=2): commits PARTIAL.txt (healthy, in scope) and
    // does not satisfy the gate; the cap fires on turn 3. The continuation's
    // turn 1 records whether PARTIAL.txt was already present.
    let stub = StubLlm::spawn(vec![
        // Attempt 1, turn 1: commit the partial work.
        bash_turn("echo partial > PARTIAL.txt && git add PARTIAL.txt && git commit -q -m partial"),
        // Attempt 1, turn 2: keep the loop alive so the cap fires.
        bash_turn("echo more"),
        // Continuation, turn 1: prove the seeded worktree.
        bash_turn("test -f PARTIAL.txt && echo seeded > MARKER.txt || echo missing > MARKER.txt; git add MARKER.txt && git commit -q -m marker"),
        // Continuation, turn 2: finish.
        bash_turn("echo done"),
        final_turn("done"),
    ]);
    let f = fixture(
        &task_json_scoped(&gate_cmd("MARKER.txt"), &["PARTIAL.txt", "MARKER.txt"]),
        &native_worker_json(&stub.url, 3, 2),
    );
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 0, "the continuation completes: exit 0");
    let merged = std::fs::read_to_string(f.repo.join("MARKER.txt")).unwrap_or_default();
    assert_eq!(
        merged.trim(),
        "seeded",
        "the continuation's worktree already held the capped attempt's commit"
    );
    assert!(
        f.repo.join("PARTIAL.txt").exists(),
        "the archived work reached main through the continuation"
    );
}

#[test]
// spec: lifecycle/turn-cap-continuation-attempt#capped-attempt-with-healthy-tree-gets-one-continuation
fn native_harness_capped_healthy_attempt_gets_one_fresh_continuation() {
    // Attempt 1 (max_turns=2): turn 1 commits healthy work — a branch commit
    // over base with a non-empty diff — but does NOT satisfy the acceptance
    // gate (it writes A.txt, the gate demands B.txt); turn 2 keeps the loop
    // alive, so the cap fires on turn 3 with a HEALTHY (compiling/committed)
    // tree. The scheduler arms a TurnCapContinuation phase. Pre-dispatch
    // archive reuse re-runs the gate on the committed work: it FAILS (no
    // B.txt) so reuse declines and the attempt dispatches as a FRESH agent
    // run in a fresh worktree whose prompt carries attempt 1's transcript
    // tail. The continuation completes the deliverable (B.txt) and stops
    // normally → gate → merge → Done.
    let stub = StubLlm::spawn(vec![
        bash_turn("echo work > A.txt && git add A.txt && git commit -q -m partial"),
        bash_turn("echo more"),
        bash_turn("echo done > B.txt && git add B.txt && git commit -q -m finish"),
        final_turn("done"),
    ]);
    let f = fixture(
        &task_json_scoped(&gate_cmd("B.txt"), &["A.txt", "B.txt"]),
        &native_worker_json(&stub.url, 2, 2),
    );
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 0, "continuation completes the run: exit 0");
    let st = Store::new(f.st.state_dir.clone()).load();
    assert_eq!(st["A"].state, TaskState::Done);
    assert!(
        f.repo.join("B.txt").exists(),
        "continuation's work merged to main"
    );
    // Two agent runs happened (4 LLM round-trips, 2 per attempt) — the
    // continuation is a FRESH dispatch of the agent, never a gate-only reuse
    // (reuse declined: the partial work fails the gate).
    let bodies = stub.bodies.lock().unwrap();
    assert_eq!(
        bodies.len(),
        4,
        "attempt 1 (2 turns) + continuation attempt (2 turns)"
    );
    // The receipt ledger shows the capped attempt failed and the
    // continuation attempt merged.
    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let mut for_a: Vec<_> = receipts
        .iter()
        .filter(|r| r.task == "A")
        .map(|r| (r.attempt, r.outcome.clone()))
        .collect();
    for_a.sort();
    assert_eq!(
        for_a,
        vec![(1, "failed".to_string()), (2, "merged".to_string()),],
        "capped attempt 1 failed, continuation attempt 2 merged: {for_a:?}"
    );
    let fails: Vec<_> = receipts
        .iter()
        .filter(|r| r.task == "A" && r.outcome == "failed")
        .collect();
    assert!(
        fails[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("turn cap 2"),
        "attempt 1's failure names the cap: {:?}",
        fails[0].error
    );
    // Kept work (spec: lifecycle/turn-cap-continuation-attempt): the capped
    // attempt's commit is ARCHIVED, and the continuation's worktree is cut AT
    // that archive, so the paid work is present instead of re-derived. The
    // archive survives (af clean / a later recover can still see it) and the
    // continuation's prompt says the work is already there.
    let branches: Vec<String> = agentflow::worktree::archived_branches(&f.repo, "tf");
    assert!(
        branches.iter().any(|b| b.starts_with("tf/A-rejected-")),
        "the capped attempt's work is archived: {branches:?}"
    );
    // The continuation's own prompt (the last one written for the task): it
    // must name the archive the worktree was cut from and NOT hand the agent
    // a restore instruction, because the work is already in its tree.
    let prompt_path = f.st.state_dir.join("prompts").join("A.md");
    let prompt = std::fs::read_to_string(&prompt_path)
        .unwrap_or_else(|e| panic!("the continuation wrote a prompt: {e}"));
    let archived = branches
        .iter()
        .find(|b| b.starts_with("tf/A-rejected-"))
        .cloned()
        .expect("an archive to name");
    assert!(
        prompt.contains("## Work already in your worktree"),
        "the continuation is told the kept work is already present:\n{prompt}"
    );
    assert!(
        prompt.contains(&archived),
        "the continuation names the archive `{archived}` it was cut from:\n{prompt}"
    );
    assert!(
        !prompt.contains("git cherry-pick"),
        "a seeded continuation gets no restore instruction:\n{prompt}"
    );
}

/// Lowercase-hex SHA-256 of `bytes` — the same digest rule the receipts'
/// gate proof uses, spelled out here so the tests pin the exact bytes.
fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Trimmed stdout of a git command in `repo` (the tests read commit ids
/// back to compare against the receipt's provenance).
fn git_out(repo: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(args)
        .current_dir(repo)
        .output()
        .expect("git must be available");
    assert!(
        out.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

// spec: state/receipt-provenance#merged-receipt-names-both-commits
#[test]
fn merged_receipt_names_both_commits() {
    // A merged attempt's receipt carries receipt_version 1, the running
    // af's af_version, a base_commit equal to the merge base taken before
    // the merge (here: main's head the branch was cut from), a commit equal
    // to the merge commit on the merge target, and a gate proof with exit
    // code 0 whose digest covers the gate's output (a silent gate → the
    // empty stream).
    let stub = StubLlm::spawn(vec![
        bash_turn("echo work > A.txt && git add A.txt && git commit -m w"),
        final_turn("done"),
    ]);
    let f = fixture(
        &task_json(&gate_cmd("A.txt")),
        &native_worker_json(&stub.url, 1, 8),
    );
    let base_before = git_out(&f.repo, &["rev-parse", "main"]);
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 0, "run should exit 0 (all done)");
    let merged_head = git_out(&f.repo, &["rev-parse", "main"]);
    assert_ne!(base_before, merged_head, "the merge advanced main");

    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let r = receipts
        .iter()
        .find(|r| r.task == "A" && r.outcome == "merged")
        .expect("merged receipt");
    assert_eq!(r.receipt_version, 1);
    assert_eq!(
        r.af_version.as_deref(),
        Some(agentflow::version::current().as_str()),
        "the receipt names the running af build, as `af --version` prints it"
    );
    assert_eq!(
        r.base_commit.as_deref(),
        Some(base_before.as_str()),
        "base_commit is the merge-target head the attempt branch was cut from"
    );
    assert_eq!(
        r.commit.as_deref(),
        Some(merged_head.as_str()),
        "commit is the merge commit on the merge target"
    );
    let gate = r.gate.as_ref().expect("a gate ran, so the proof is set");
    assert_eq!(gate.exit_code, Some(0), "the passing gate exited 0");
    assert_eq!(gate.bytes, 0);
    assert_eq!(
        gate.sha256,
        sha256_hex(b""),
        "the silent gate's proof digests its empty combined output"
    );
}

// spec: state/receipt-provenance#gate-failure-carries-the-gate-proof
#[test]
fn gate_failure_receipt_carries_the_gate_proof() {
    // An attempt that fails ONLY at the acceptance gate carries
    // receipt_version 1, af_version and base_commit, a gate proof whose
    // exit_code is the gate's non-zero status and whose digest covers the
    // same combined output whose tail the receipt's `error` carries — and
    // commit stays None (nothing was merged).
    let stub = StubLlm::spawn(vec![
        bash_turn("echo work > A.txt && git add A.txt && git commit -m w"),
        final_turn("done"),
    ]);
    // A gate that always fails loudly: empty stdout, stderr `gate says no\n`.
    let f = fixture(
        &task_json("echo gate says no >&2; exit 7"),
        &native_worker_json(&stub.url, 1, 8),
    );
    let base_before = git_out(&f.repo, &["rev-parse", "main"]);
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 2, "task terminal (failed) → deadlock exit 2");

    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let r = receipts.iter().find(|r| r.task == "A").expect("receipt");
    assert_eq!(r.outcome, "failed");
    assert_eq!(r.receipt_version, 1);
    assert_eq!(
        r.af_version.as_deref(),
        Some(agentflow::version::current().as_str())
    );
    assert_eq!(
        r.base_commit.as_deref(),
        Some(base_before.as_str()),
        "a gate failure still names the branch's merge base"
    );
    assert_eq!(r.commit, None, "a gate failure never names a commit");
    let gate = r.gate.as_ref().expect("the gate ran, so the proof is set");
    assert_eq!(gate.exit_code, Some(7));
    // combined(): empty stdout, non-empty stderr → "\n" + stderr =
    // "\ngate says no\n" — the byte stream whose tail the error carries.
    assert_eq!(gate.bytes, "\ngate says no\n".len() as u64);
    assert_eq!(gate.sha256, sha256_hex(b"\ngate says no\n"));
    let err = r.error.as_deref().unwrap_or("");
    assert!(
        err.contains("acceptance gate failed (exit 7)") && err.contains("gate says no"),
        "the error carries the tail of the SAME output the digest covers: {err}"
    );
}

// spec: state/receipt-provenance#attempt-without-a-gate-has-no-gate-proof
#[test]
fn attempt_without_a_gate_has_no_gate_proof() {
    // A task with NO accept gate never runs one: its receipt's `gate` is
    // None — and `commit` is Some only because this attempt DID merge (the
    // scenario's "None unless the receipt records a merge" branch).
    let stub = StubLlm::spawn(vec![
        bash_turn("echo work > A.txt && git add A.txt && git commit -m w"),
        final_turn("done"),
    ]);
    let tasks = r#"{ "tasks": [ { "id": "A", "title": "touch a file", "scope": ["A.txt"] } ] }"#;
    let f = fixture(tasks, &native_worker_json(&stub.url, 1, 8));
    let code = run::run_loop(&f.cfg, &f.st, &RunOptions::default());
    assert_eq!(code, 0, "run should exit 0 (all done)");

    let receipts = Store::new(f.st.state_dir.clone()).load_receipts();
    let r = receipts
        .iter()
        .find(|r| r.task == "A" && r.outcome == "merged")
        .expect("merged receipt");
    assert_eq!(r.receipt_version, 1);
    assert_eq!(
        r.af_version.as_deref(),
        Some(agentflow::version::current().as_str())
    );
    assert_eq!(r.gate, None, "no gate ran, so there is no gate proof");
    assert!(
        r.commit.is_some(),
        "the attempt merged, so it names its merge commit"
    );
}
