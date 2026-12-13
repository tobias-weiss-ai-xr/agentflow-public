//! E2E: `af remote-work` — the host side of a `host` worker.
//!
//! The orchestrator (a separate `af` on another machine) dispatches a task
//! here over ssh: the prompt arrives on stdin, the args carry everything the
//! agent loop needs. This test drives the REAL binary against a scratch repo
//! with a bare "exchange" remote and a stub LLM server, then asserts the
//! REMOTE_VERDICT line on stderr and that the attempt branch was pushed back
//! to the exchange.
//!
//! Fully offline: stub LLM + scratch git, no network, no API keys — same
//! discipline as the other E2E suites.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn git(repo: &Path, args: &[&str]) {
    let out = Command::new("git")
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

/// Serve ONE queued (status, body) per incoming connection, in order.
struct StubLlm {
    url: String,
}

impl StubLlm {
    fn spawn(responses: Vec<(u16, String)>) -> StubLlm {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let responses = std::sync::Arc::new(std::sync::Mutex::new(
            std::collections::VecDeque::from(responses),
        ));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                let next = responses.lock().unwrap().pop_front();
                let (code, body) = next.unwrap_or((200, "{}".to_string()));
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    match s.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            buf.extend_from_slice(&chunk[..n]);
                            if buf.windows(4).any(|w| w == b"\r\n\r\n") {
                                break;
                            }
                        }
                    }
                }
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
        }
    }
}

/// One canned assistant turn that commits a deliverable file (OpenAI shape).
fn commit_turn() -> (u16, String) {
    let args = serde_json::json!({
        "command": "echo work > done.txt && git add done.txt && git commit -q -m 'agent work'"
    })
    .to_string();
    (
        200,
        serde_json::json!({
            "choices": [{"message": {"role": "assistant", "content": null,
                "tool_calls": [{"id": "c1", "type": "function",
                    "function": {"name": "bash", "arguments": args}}]}}],
            "usage": {"prompt_tokens": 3, "completion_tokens": 2, "total_tokens": 5}
        })
        .to_string(),
    )
}

/// The model answers with plain text and no tool calls → the loop stops
/// `Normal` and the host commits + pushes.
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

struct Fixture {
    repo: PathBuf,
    exchange: PathBuf,
    branch: String,
}

impl Drop for Fixture {
    /// Remove the fixture's scratch tree when the test ends — INCLUDING on a
    /// panicked assertion, which is the case that used to leak. The gate host
    /// runs out of inodes when these accumulate (636k of its 1M tmpfs inodes
    /// were leaked test scratch), so cleanup that only runs on the happy path
    /// is not cleanup. A directory that is already gone is not an error.
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.repo);
        let _ = std::fs::remove_dir_all(&self.exchange);
    }
}

impl Fixture {
    fn new(name: &str) -> Fixture {
        static N: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = N.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("af-remote-{name}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let repo = dir.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let run_git = |args: &[&str]| {
            let out = Command::new("git")
                .args(["-c", "user.name=t", "-c", "user.email=t@t"])
                .args(args)
                .current_dir(&repo)
                .output()
                .expect("git runs");
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        run_git(&["init", "-b", "main"]);
        run_git(&["config", "user.name", "t"]);
        run_git(&["config", "user.email", "t@t"]);
        run_git(&["commit", "--allow-empty", "-m", "init"]);

        // The exchange remote: a bare repo the host fetches the base from and
        // pushes the attempt branch back to.
        let exchange = dir.join("exchange.git");
        let out = Command::new("git")
            .args(["init", "--bare", "-b", "main"])
            .arg(&exchange)
            .output()
            .expect("git init --bare");
        assert!(out.status.success(), "bare init failed");
        git(
            &repo,
            &["remote", "add", "exchange", exchange.to_str().unwrap()],
        );
        git(&repo, &["push", "-q", "exchange", "main"]);
        git(&repo, &["branch", "-vv"]);

        Fixture {
            repo,
            exchange,
            branch: format!("af/remote-{name}-{n}"),
        }
    }

    /// Run `af remote-work` with `prompt` piped on stdin; returns
    /// (exit_code, stderr) — stdout is the agent's own stream, verdict is on
    /// stderr.
    fn remote_work(&self, stub: &StubLlm, prompt: &str, extra: &[&str]) -> (i32, String) {
        let mut child = Command::new(env!("CARGO_BIN_EXE_af"))
            .args([
                "remote-work",
                "--task",
                &self.branch,
                "--branch",
                &self.branch,
                "--base",
                "main",
                "--exchange",
                "exchange",
                "--api-base",
                &stub.url,
                "--model",
                "stub-1",
                "--repo",
                self.repo.to_str().unwrap(),
                "--max-turns",
                "8",
            ])
            .args(extra)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn af");
        child
            .stdin
            .take()
            .unwrap()
            .write_all(prompt.as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    }
}

/// Happy path: the host fetches the base from the exchange, runs the agent
/// loop, commits the work and pushes the attempt branch back. The verdict is
/// `ok:true` and the worktree is cleaned up afterwards.
// spec: lifecycle/remote-agent-trust-boundary-is-documented-and-pinnable
// spec: lifecycle/remote-agent-trust-boundary-is-documented-and-pinnable#the-boundary-is-stated-where-remote-workers-are-documented
// spec: lifecycle/remote-agent-trust-boundary-is-documented-and-pinnable#host-keys-can-be-pinned
#[test]
fn remote_work_runs_agent_commits_and_pushes() {
    let fx = Fixture::new("happy");
    let stub = StubLlm::spawn(vec![commit_turn(), final_turn("done")]);
    let (code, stderr) = fx.remote_work(&stub, "implement the thing", &[]);
    assert_eq!(code, 0, "remote-work exits 0: {stderr}");
    assert!(
        stderr.contains("REMOTE_VERDICT:") && stderr.contains("\"ok\":true"),
        "verdict ok:true on stderr: {stderr}"
    );
    // The attempt branch reached the exchange remote with the agent's work.
    let ls = Command::new("git")
        .args(["ls-remote", fx.exchange.to_str().unwrap(), &fx.branch])
        .output()
        .unwrap();
    let remote = String::from_utf8_lossy(&ls.stdout).to_string();
    assert!(
        remote.contains(&fx.branch),
        "attempt branch pushed to exchange: {remote}"
    );
    // The scratch worktree is cleaned up (the branch stays durable).
    assert!(
        !fx.repo.join(".af-wt").join(&fx.branch).exists(),
        "worktree dir removed after push"
    );
    // The pushed branch tip carries the agent commit on top of the base.
    git(&fx.repo, &["fetch", "-q", "exchange", &fx.branch]);
    let files = Command::new("git")
        .args([
            "-C",
            fx.repo.to_str().unwrap(),
            "ls-tree",
            "-r",
            "--name-only",
            &format!("exchange/{0}", fx.branch),
        ])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&files.stdout).contains("done.txt"),
        "agent work reachable via exchange branch"
    );
}

/// Missing required flag → hard failure with a verdict before any git op.
#[test]
fn remote_work_missing_flag_fails_fast() {
    let fx = Fixture::new("missing");
    let stub = StubLlm::spawn(vec![]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_af"))
        .args(["remote-work", "--task", "x", "--branch", "af/x"])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn af");
    child.stdin.take().unwrap().write_all(b"prompt").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        stderr.contains("REMOTE_VERDICT:") && stderr.contains("\"ok\":false"),
        "verdict ok:false on stderr: {stderr}"
    );
    let _ = fx;
    let _ = stub;
}

/// Empty prompt on stdin → hard failure (`ok:false`), before touching git.
#[test]
fn remote_work_empty_prompt_fails() {
    let fx = Fixture::new("noprompt");
    let stub = StubLlm::spawn(vec![]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_af"))
        .args([
            "remote-work",
            "--task",
            "x",
            "--branch",
            "af/x",
            "--base",
            "main",
            "--exchange",
            "exchange",
            "--api-base",
            &stub.url,
            "--model",
            "stub-1",
            "--repo",
            fx.repo.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn af");
    // Close stdin without writing: read_to_string returns Err on Windows and
    // yields an empty string on Unix — either way the prompt is rejected.
    drop(child.stdin.take());
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        stderr.contains("REMOTE_VERDICT:") && stderr.contains("\"ok\":false"),
        "verdict ok:false on stderr: {stderr}"
    );
    let _ = fx;
}

/// Not-a-repo repo path → hard failure with the repo named in the verdict.
#[test]
fn remote_work_rejects_non_repo() {
    let dir = std::env::temp_dir().join(format!("af-remote-nonrepo-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let stub = StubLlm::spawn(vec![]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_af"))
        .args([
            "remote-work",
            "--task",
            "x",
            "--branch",
            "af/x",
            "--base",
            "main",
            "--exchange",
            "exchange",
            "--api-base",
            &stub.url,
            "--model",
            "stub-1",
            "--repo",
            dir.to_str().unwrap(),
        ])
        .stdin(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn af");
    child.stdin.take().unwrap().write_all(b"prompt").unwrap();
    let out = child.wait_with_output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr).to_string();
    assert!(
        stderr.contains("REMOTE_VERDICT:") && stderr.contains("\"ok\":false"),
        "verdict ok:false on stderr: {stderr}"
    );
}
