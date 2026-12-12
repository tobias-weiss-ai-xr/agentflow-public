//! Director transport (spec: director/director-request-carries-the-campaign-state):
//! the consultation request rendered as a prompt, and the one-shot trip to
//! the director worker.
//!
//! The request is pure text — goal statement, done-gate output, a per-task
//! summary, remaining budgets, prior actions, the reason — so the whole
//! thing is unit-testable without a model. The transport reuses the
//! ordinary worker plumbing: builtin workers go through
//! `harness::complete_once` (one turn, `[system, user]`, NO tools), CLI
//! workers through `execute::consult_cli` (same argv/env/timeouts as a task
//! attempt, no worktree). Whatever comes back is parsed by
//! [`super::actions::parse`], never trusted.

use super::actions::{task_facts, Budget, TaskFact};
use crate::config::{Goal, Settings, Worker};
use crate::memory::Entry;
use crate::state::Store;
use std::collections::{BTreeMap, HashMap};
use std::path::Path;
use std::time::Instant;

/// Role instructions for the director: what it may and may not do. Sent as
/// the system message of the single-turn completion.
pub const SYSTEM_PROMPT: &str = "You are the director of a coding campaign run by agentflow. \
You are consulted only when the campaign is stuck or has finished its task list. \
You cannot run commands, edit files, or mark work done; you can only answer with a JSON array of actions. \
Every action is validated and journaled; an accept gate, never you, decides whether work is merged. \
Answer with the JSON array only — no prose before or after it.";

/// Everything the request tells the director, except the memory snippets.
#[derive(Debug, Clone)]
pub struct Request<'a> {
    pub round: u32,
    /// Why now: `deadlock`, `retries_exhausted`, `goal_unmet`, `budget`,
    /// `check` (spec: director/director-is-consulted-only-at-decision-points).
    pub reason: &'a str,
    /// One human sentence naming the tasks involved (e.g. "`t3` is blocked
    /// by failed `t1`").
    pub explanation: String,
    pub goal: &'a Goal,
    /// Tail of the done gate's last output, when it has run.
    pub done_output: Option<&'a str>,
    pub facts: &'a BTreeMap<String, TaskFact>,
    pub budget: &'a Budget,
    /// Applied-action summaries of the previous consultations, oldest first.
    pub prior: &'a [String],
    /// The repo's source files, scope-ranked and bounded (`repo_map`); the
    /// director consults without tools, so this is the only repo it sees.
    pub repo_map: Option<&'a str>,
}

/// Maximum lines of the repo map (one file per line).
pub const REPO_MAP_MAX_LINES: usize = 300;
/// File extensions the repo map lists (source and build files; docs and
/// fixtures are noise for scope-writing).
const REPO_MAP_EXT: [&str; 10] = [
    "rs", "ts", "tsx", "js", "jsx", "py", "go", "cjs", "sh", "toml",
];
/// Directory names never descended into.
const REPO_MAP_SKIP: [&str; 6] = [".git", "target", "node_modules", "dist", ".trunk", "pkg"];

/// The repo as the director may scope it: relative paths of source files,
/// files under the existing tasks' scope prefixes first (they point at the
/// areas the campaign is about), then the rest, bounded to REPO_MAP_MAX_LINES.
/// `None` when the root is not a directory — the request then says so.
pub fn repo_map(root: &std::path::Path, scopes: &[String]) -> Option<String> {
    if !root.is_dir() {
        return None;
    }
    let mut files: Vec<String> = Vec::new();
    fn walk(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<String>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
        entries.sort_by_key(|e| e.file_name());
        for e in entries {
            let p = e.path();
            let name = e.file_name().to_string_lossy().to_string();
            if p.is_dir() {
                if !REPO_MAP_SKIP.contains(&name.as_str()) {
                    walk(root, &p, out);
                }
            } else if p
                .extension()
                .map(|x| REPO_MAP_EXT.contains(&x.to_string_lossy().as_ref()))
                .unwrap_or(false)
            {
                if let Ok(rel) = p.strip_prefix(root) {
                    out.push(rel.to_string_lossy().to_string());
                }
            }
        }
    }
    walk(root, root, &mut files);
    let under = |f: &String| {
        scopes
            .iter()
            .any(|s| f.starts_with(s.trim_end_matches('/')))
    };
    files.sort_by_key(|f| (!under(f), f.clone()));
    let total = files.len();
    files.truncate(REPO_MAP_MAX_LINES);
    let mut out = String::new();
    for f in &files {
        out.push_str(f);
        out.push('\n');
    }
    if total > files.len() {
        out.push_str(&format!(
            "… {} more files not listed\n",
            total - files.len()
        ));
    }
    Some(out)
}

/// Maximum characters of done-gate output echoed into the request.
const DONE_OUTPUT_TAIL: usize = 1500;

/// Render the request as the user message. Pure. `history` are the
/// receipts of the tasks the decision point is about (exhausted / blocked),
/// newest last, rendered as the attempt history the spec asks for.
pub fn render(req: &Request, memory: &[Entry], history: &[crate::state::Receipt]) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "# Director consultation — round {}\n\nREASON: {}\n{}\n\n",
        req.round, req.reason, req.explanation
    ));
    out.push_str("## Goal\n");
    out.push_str(&format!("{}\n", req.goal.statement.trim()));
    out.push_str(&format!(
        "Done when this command exits 0: `{}`\n",
        req.goal.done.trim()
    ));
    if let Some(p) = req
        .goal
        .done_prose
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    {
        out.push_str(&format!("Done means:\n{p}\n"));
    }
    out.push('\n');
    out.push_str("## Done gate\n");
    match req.done_output.map(str::trim).filter(|o| !o.is_empty()) {
        Some(o) => out.push_str(&format!(
            "Last output (exit non-zero):\n```\n{}\n```\n",
            tail(o, DONE_OUTPUT_TAIL)
        )),
        None => out.push_str("Not run yet.\n"),
    }
    out.push('\n');
    match req.repo_map {
        Some(m) => {
            out.push_str("## Repository\n");
            out.push_str("Relative paths that exist (source files; the campaign's scope areas first). \
A scope entry must be one of these paths, a directory among them, or a new file or \
directory directly inside an existing one — anything else is rejected at add time.\n");
            out.push_str(m);
        }
        None => out.push_str("## Repository\nNot available — scope entries must stay inside paths the tasks already name.\n"),
    }
    out.push_str("## Tasks\n");
    out.push_str(
        "Done means merged into the base branch — its scope is delivered; never add a task that repeats one.\n",
    );
    for f in req.facts.values() {
        out.push_str(&format!(
            "- {} \"{}\" — {}, attempts {}\n",
            f.id,
            f.title.trim(),
            f.status,
            f.attempts
        ));
        if let Some(e) = &f.last_error {
            out.push_str(&format!("  last error: {e}\n"));
        }
    }
    out.push('\n');
    out.push_str("## Remaining budget\n");
    let b = req.budget;
    out.push_str(&format!(
        "- consultations: {} of {} left\n",
        b.max_rounds.saturating_sub(b.rounds_used),
        b.max_rounds
    ));
    out.push_str(&format!(
        "- new tasks: {} of {} left\n",
        b.max_new_tasks.saturating_sub(b.tasks_added),
        b.max_new_tasks
    ));
    match b.max_cost_usd {
        Some(cap) => out.push_str(&format!(
            "- director cost: {:.4} of {cap:.4} USD spent\n",
            b.spent_usd
        )),
        None => out.push_str(&format!(
            "- director cost: {:.4} USD spent (no cap)\n",
            b.spent_usd
        )),
    }
    out.push('\n');
    if !history.is_empty() {
        out.push_str("## Receipt history of the tasks in question\n");
        let mut sorted: Vec<&crate::state::Receipt> = history.iter().collect();
        sorted.sort_by_key(|r| (r.task.clone(), r.attempt));
        for r in sorted {
            out.push_str(&format!(
                "- {} attempt {} on {} ({}): {}\n",
                r.task,
                r.attempt,
                r.worker,
                r.outcome,
                clip(r.error.as_deref().unwrap_or("no error"), 300)
            ));
        }
        out.push('\n');
    }
    out.push_str("## Previous director actions\n");
    if req.prior.is_empty() {
        out.push_str("none\n");
    } else {
        for p in req.prior {
            out.push_str(&format!("- {p}\n"));
        }
    }
    out.push('\n');
    out.push_str("## Persistent memory\n");
    if memory.is_empty() {
        out.push_str("none\n");
    } else {
        for e in memory {
            out.push_str(&format!(
                "- [{}] {} — {}{}\n",
                e.category,
                e.topic.trim(),
                e.content.trim(),
                if e.superseded_by.is_some() {
                    " (superseded)"
                } else {
                    ""
                }
            ));
        }
    }
    out.push('\n');
    out.push_str(HOW_TO_ANSWER);
    out
}

/// The protocol reminder appended to every request. Keep in lockstep with
/// `actions::Action` / `actions::Revise::ALLOWED`.
pub const HOW_TO_ANSWER: &str = "## How to answer\n\
Answer with ONLY a JSON array of action objects. Kinds:\n\
- {\"kind\":\"add_task\",\"id\":\"t9\",\"title\":\"…\",\"scope\":[\"src/x/\"],\"accept\":\"<shell cmd>\",\"acceptance_prose\":\"…\",\"deps\":[\"t1\"]}  (id: letters, digits, '-', '_' only — no spaces: it becomes the git branch name)\n\
- {\"kind\":\"spawn_subtask\", …same fields as add_task…}\n\
- {\"kind\":\"revise_task\",\"id\":\"t3\",\"scope\":[\"…\"],\"accept\":\"…\",\"acceptance_prose\":\"…\",\"context\":\"…\",\"title\":\"…\",\"priority\":\"HIGH\"}  (only these fields may change; never deps or readonly)\n\
- {\"kind\":\"retry_with_hint\",\"id\":\"t1\",\"hint\":\"what to do differently\"}  (only for a failed task whose attempts are exhausted; granted once)\n\
- {\"kind\":\"request_budget\",\"add_rounds\":2,\"add_new_tasks\":5,\"add_cost_usd\":1.0}\n\
- {\"kind\":\"declare_done\"}  (the done gate still decides)\n\
- {\"kind\":\"give_up\",\"reason\":\"…\"}\n";

/// Last `max` characters of `s` (whole lines), headed by `…` when cut.
/// One line, at most `max` chars.
fn clip(s: &str, max: usize) -> String {
    let line = s.lines().next().unwrap_or("").trim();
    if line.chars().count() <= max {
        line.to_string()
    } else {
        let t: String = line.chars().take(max).collect();
        format!("{t}…")
    }
}

fn tail(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let cut = &s[s.len() - max..];
    let cut = cut
        .char_indices()
        .find(|(_, c)| c.is_ascii())
        .map(|(i, _)| &cut[i..])
        .unwrap_or(cut);
    let mut body = cut;
    if let Some(nl) = body.find('\n') {
        body = &body[nl + 1..];
    }
    format!("…\n{body}")
}

/// What one consultation cost and said.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Consulted {
    /// The director's answer text (the model's final message).
    pub text: String,
    pub tokens: Option<u64>,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub turns: Option<u32>,
    /// Provider-reported cost in micro-USD, when reported strictly > 0.
    pub cost_micros: Option<u64>,
    pub wall_clock_s: f64,
    /// Transport failure (`harness: …`, `agent exited …`). The consultation
    /// is journaled with it and counts as a round.
    pub error: Option<String>,
}

/// Run ONE consultation: dispatch to the director worker (builtin harness
/// or CLI), lift the answer out of the stream. Pure of judgement — the
/// caller parses, validates and journals.
#[allow(clippy::too_many_arguments)] // flat transport bundle, see `execute::consult_cli`
pub fn consult(
    st: &Settings,
    store: &Store,
    worker: &Worker,
    system: &str,
    user: &str,
    round: u32,
    cwd: &Path,
    log: &dyn Fn(&str),
) -> Consulted {
    let start = Instant::now();
    let native = worker.cli == crate::harness::BUILTIN;
    if native {
        let out = crate::harness::complete_once(worker, st, system, user, log);
        let tokens = Some(out.total_tokens).filter(|t| *t > 0);
        // The native harness reports tokens, not money: price the turn with
        // the worker's declared `price_per_mtok_usd` (the same estimate the
        // ledger applies to a receipt without measured micros) so the
        // journal's spend agrees with the ledger's.
        let cost_micros = crate::cost::attempt_expense(
            None,
            crate::cost::basis(worker.params_b, worker.price_per_mtok_usd),
            tokens,
            &[],
        )
        .and_then(|e| match e {
            crate::cost::Expense::Usd { micros, .. } => Some(micros),
            _ => None,
        });
        return Consulted {
            text: out.final_text,
            tokens,
            prompt_tokens: out.prompt_tokens,
            completion_tokens: out.completion_tokens,
            turns: Some(out.turns),
            cost_micros,
            wall_clock_s: start.elapsed().as_secs_f64(),
            error: out.error,
        };
    }
    let out = crate::execute::consult_cli(st, store, worker, "director", user, round, cwd, log);
    let mut text = out.stdout.clone();
    let (mut tokens, mut cost_micros) = (None, None);
    if worker.output == "json" {
        let t = crate::transcript::parse(&out.stdout);
        if let Some(u) = t.usage {
            tokens = Some(u.total_tokens).filter(|t| *t > 0);
            cost_micros = u.cost_micros;
        }
        text = t.final_text.unwrap_or_else(|| t.rendered.clone());
    }
    let error = if out.passed() {
        None
    } else {
        let last =
            crate::execute::last_output_line(&out).unwrap_or_else(|| out.stderr.trim().to_string());
        let exit = out
            .code
            .map(|c| c.to_string())
            .unwrap_or_else(|| "-".into());
        Some(format!(
            "director worker exited {:?} (code {exit}){}",
            out.kind,
            if last.is_empty() {
                String::new()
            } else {
                format!("; last output: {last}")
            }
        ))
    };
    Consulted {
        text,
        tokens,
        prompt_tokens: None,
        completion_tokens: None,
        turns: None,
        cost_micros,
        wall_clock_s: start.elapsed().as_secs_f64(),
        error,
    }
}

/// Memory snippets for a `mcp: true` director worker (spec:
/// director-request-carries-the-campaign-state): the live entries of the
/// campaign project that score highest for the goal statement.
pub fn memory_snippets(
    lookup: &dyn Fn(&str) -> Option<String>,
    project: &str,
    query: &str,
    limit: usize,
) -> Vec<Entry> {
    let entries = crate::memory::load(&crate::memory::store_file(&crate::memory::store_dir(
        lookup,
    )));
    crate::memory::search(&entries, query, None, limit)
        .into_iter()
        .filter(|e| e.project.is_empty() || e.project == project)
        .collect()
}

/// Facts + request builder shorthand used by the control loop and tests.
pub fn facts_for(
    cfg: &crate::config::Config,
    status: &HashMap<String, crate::state::TaskStatus>,
) -> BTreeMap<String, TaskFact> {
    task_facts(cfg, status)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::DirectorConfig;
    use serde_json::json;
    use std::io::{Read, Write};
    use std::sync::{Arc, Mutex};

    fn goal() -> Goal {
        Goal {
            statement: "Ship the README quickstart.".into(),
            done: "test -f README.md".into(),
            done_prose: Some("A reader can install af in one line.".into()),
            director: Some(
                serde_json::from_str::<DirectorConfig>(r#"{"worker":"boss","max_cost_usd":2.0}"#)
                    .unwrap(),
            ),
        }
    }

    fn facts() -> BTreeMap<String, TaskFact> {
        [
            (
                "t1",
                "write quickstart",
                "failed",
                3,
                Some("gate failed: README.md missing\nmore"),
            ),
            ("t2", "link docs", "ready", 0, None),
        ]
        .into_iter()
        .map(|(id, title, status, attempts, err)| {
            (
                id.to_string(),
                TaskFact {
                    id: id.into(),
                    title: title.into(),
                    status: status.into(),
                    attempts,
                    last_error: err.map(str::to_string),
                },
            )
        })
        .collect()
    }

    // spec: director/director-request-carries-the-campaign-state
    #[test]
    // Campaign lesson: the director scoped six added tasks to invented layouts
    // (`engine/src/model.rs` at the repo root). It consults without tools; the
    // map is the repo it sees — scope areas first, bounded, noise skipped.
    fn repo_map_is_scope_ranked_bounded_and_skips_build_dirs() {
        let dir = std::env::temp_dir().join(format!("af-director-map-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for f in [
            "Cargo.toml",
            "src/lib.rs",
            "src/ops/mod.rs",
            "docs/x.md",
            "target/debug/x.rs",
            "apps/web/src/ribbon/ops/ai.rs",
            ".git/config.rs",
        ] {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, "").unwrap();
        }
        let m = repo_map(&dir, &["apps/web/".into()]).unwrap();
        assert_eq!(
            m,
            "apps/web/src/ribbon/ops/ai.rs\nCargo.toml\nsrc/lib.rs\nsrc/ops/mod.rs\n"
        );
        assert_eq!(repo_map(&dir.join("nope"), &[]), None);
        // bounded
        for i in 0..(REPO_MAP_MAX_LINES + 5) {
            std::fs::write(dir.join(format!("src/f{i}.rs")), "").unwrap();
        }
        let m = repo_map(&dir, &[]).unwrap();
        assert!(m.ends_with("… 9 more files not listed\n"), "{m}");
        assert!(m.lines().count() <= REPO_MAP_MAX_LINES + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn render_carries_goal_done_output_tasks_budgets_prior_and_memory() {
        let g = goal();
        let mut b = Budget::from_director(g.director.as_ref().unwrap());
        b.rounds_used = 2;
        b.spent_usd = 0.25;
        let prior = vec!["round 1 (deadlock): added task t9".to_string()];
        let mem: Entry = serde_json::from_value(json!({
            "topic": "README gate",
            "content": "The gate needs `pandoc` installed.",
            "category": "warning",
            "project": "agentflow"
        }))
        .unwrap();
        let req = Request {
            round: 3,
            reason: "goal_unmet",
            explanation: "done gate failed: README.md missing".into(),
            goal: &g,
            done_output: Some("test -f README.md\nREADME.md: No such file"),
            facts: &facts(),
            budget: &b,
            prior: &prior,
            repo_map: Some("src/lib.rs\n"),
        };
        let text = render(&req, &[mem], &[]);
        assert!(
            text.contains("## Repository\nRelative paths that exist"),
            "{text}"
        );
        assert!(text.contains("src/lib.rs\n## Tasks\n"), "{text}");
        // Campaign lesson: the director re-added tasks whose scope a Done task had
        // already delivered — "Done" needs its meaning next to the list.
        assert!(
            text.contains("## Tasks\nDone means merged into the base branch — its scope is delivered; never add a task that repeats one."),
            "{text}"
        );
        assert!(text.starts_with("# Director consultation — round 3\n\nREASON: goal_unmet\ndone gate failed: README.md missing\n"), "{text}");
        assert!(text.contains("Ship the README quickstart.\nDone when this command exits 0: `test -f README.md`\nDone means:\nA reader can install af in one line.\n"), "{text}");
        assert!(text.contains("Last output (exit non-zero):\n```\ntest -f README.md\nREADME.md: No such file\n```"), "{text}");
        assert!(text.contains("- t1 \"write quickstart\" — failed, attempts 3\n  last error: gate failed: README.md missing\n"), "{text}");
        assert!(
            text.contains("- t2 \"link docs\" — ready, attempts 0\n"),
            "{text}"
        );
        assert!(text.contains("- consultations: 6 of 8 left\n- new tasks: 20 of 20 left\n- director cost: 0.2500 of 2.0000 USD spent\n"), "{text}");
        assert!(
            text.contains("## Previous director actions\n- round 1 (deadlock): added task t9\n"),
            "{text}"
        );
        assert!(text.contains("## Persistent memory\n- [warning] README gate — The gate needs `pandoc` installed.\n"), "{text}");
        assert!(
            text.trim_end().ends_with(HOW_TO_ANSWER.trim_end()),
            "protocol reminder is last"
        );
        // No done output / no memory / no prior / no cap.
        let req = Request {
            round: 1,
            reason: "deadlock",
            explanation: "t2 is blocked by failed t1".into(),
            goal: &g,
            done_output: Some("  "),
            facts: &facts(),
            budget: &b,
            repo_map: None,
            prior: &[],
        };
        let text = render(&req, &[], &[]);
        assert!(text.contains("## Done gate\nNot run yet.\n"), "{text}");
        assert!(
            text.contains("## Previous director actions\nnone\n"),
            "{text}"
        );
        assert!(text.contains("## Persistent memory\nnone\n"), "{text}");
        let b2 = Budget::from_director(
            &serde_json::from_str::<DirectorConfig>(r#"{"worker":"boss"}"#).unwrap(),
        );
        let f2 = facts();
        let req = Request {
            round: 1,
            reason: "budget",
            explanation: String::new(),
            goal: &g,
            done_output: None,
            facts: &f2,
            budget: &b2,
            repo_map: None,
            prior: &[],
        };
        let text = render(&req, &[], &[]);
        assert!(
            text.contains("- director cost: 0.0000 USD spent (no cap)\n"),
            "{text}"
        );
        assert!(text.contains("- consultations: 8 of 8 left\n"), "{text}");
        // A superseded memory entry is flagged; a long done-gate line is
        // clipped on a character boundary.
        let superseded: Entry = serde_json::from_value(json!({
            "topic": "old gate", "content": "was `pandoc`, now `ronnn`", "category": "insight",
            "superseded_by": "mem_2"
        }))
        .unwrap();
        let mut long = facts();
        long.get_mut("t1").unwrap().last_error = Some("e".repeat(100));
        let req = Request {
            round: 1,
            reason: "deadlock",
            explanation: String::new(),
            goal: &g,
            done_output: None,
            facts: &long,
            budget: &b2,
            repo_map: None,
            prior: &[],
        };
        let text = render(&req, &[superseded], &[]);
        assert!(
            text.contains("- [insight] old gate — was `pandoc`, now `ronnn` (superseded)\n"),
            "{text}"
        );
        assert!(
            text.contains(&format!("  last error: {}\n", "e".repeat(100))),
            "task errors are not clipped: {text}"
        );
        assert_eq!(clip("  short  ", 60), "short");
        assert_eq!(clip("", 60), "");
        assert_eq!(clip("multiline\ntext", 60), "multiline");
        assert_eq!(clip(&"é".repeat(70), 60), format!("{}…", "é".repeat(60)));
        let long_err = crate::state::Receipt {
            task: "t1".into(),
            attempt: 1,
            worker: "w1".into(),
            model: "m".into(),
            wall_clock_s: 0.1,
            tokens: Some(10),
            turns: Some(1),
            prompt_tokens: None,
            completion_tokens: None,
            ts: 0,
            outcome: "failed".into(),
            error: Some(format!("{}\nsecond line", "x".repeat(400))),
            cost_micros: None,
            contracts: None,
            failure_class: None,
            receipt_version: 1,
            af_version: None,
            base_commit: None,
            commit: None,
            gate: None,
        };
        assert!(
            render(&req, &[], &[long_err]).contains(&format!(
                "- t1 attempt 1 on w1 (failed): {}…\n",
                "x".repeat(300)
            )),
            "receipt errors: first line, clipped at 300"
        );
    }

    #[test]
    fn tail_cuts_on_line_boundaries() {
        assert_eq!(tail("short", 10), "short");
        let long = "first\n".to_string() + &"x".repeat(50) + "\nlast line";
        let t = tail(&long, 20);
        assert!(t.starts_with("…\n") && t.ends_with("last line"), "{t}");
        assert!(!t.contains("first"), "{t}");
    }

    /// Minimal OpenAI-compatible stub: records request bodies, answers in
    /// order. Same shape as the E2E `StubLlm`, kept local so the director
    /// transport is covered in-process (llvm-cov counts no child coverage).
    struct Stub {
        url: String,
        bodies: Arc<Mutex<Vec<String>>>,
    }

    fn drain(s: &mut std::net::TcpStream) -> String {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            match s.read(&mut chunk) {
                Ok(0) | Err(_) => return String::new(),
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

    impl Stub {
        fn spawn(responses: Vec<(u16, String)>) -> Stub {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let queue: Arc<Mutex<std::collections::VecDeque<(u16, String)>>> =
                Arc::new(Mutex::new(responses.into()));
            let bodies = Arc::new(Mutex::new(Vec::new()));
            let sink = bodies.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    let Ok(mut s) = stream else { break };
                    let next = queue.lock().unwrap().pop_front();
                    let (code, body) = next.unwrap_or((200, "{}".to_string()));
                    let req = drain(&mut s);
                    sink.lock().unwrap().push(req);
                    let resp = format!(
                        "HTTP/1.1 {code} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes());
                    let _ = s.flush();
                }
            });
            Stub {
                url: format!("http://{addr}/v1"),
                bodies,
            }
        }
    }

    fn boss(url: &str) -> Worker {
        serde_json::from_str(&format!(
            r#"{{"name":"boss","provider":"openai","model":"gpt-4o","enabled":true,"cli":"builtin","api_base":"{url}","price_per_mtok_usd":10.0}}"#
        ))
        .unwrap()
    }

    fn settings(dir: &Path) -> Settings {
        Settings {
            repo_dir: dir.to_path_buf(),
            state_dir: dir.join("state"),
            agent_timeout_s: 10,
            ..Settings::from_env()
        }
    }

    fn answer(text: &str, tokens: u64) -> (u16, String) {
        (
            200,
            json!({"choices":[{"message":{"role":"assistant","content":text}}],
                   "usage":{"total_tokens":tokens,"prompt_tokens":tokens-10,"completion_tokens":10}})
            .to_string(),
        )
    }

    // spec: director/director-request-carries-the-campaign-state#transport-is-the-configured-worker
    #[test]
    fn builtin_consult_is_a_single_tool_less_system_user_turn() {
        let dir = std::env::temp_dir().join(format!("af-dir-prompt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::new(dir.join("state"));
        let stub = Stub::spawn(vec![answer("[{\"kind\":\"declare_done\"}]", 120)]);
        let w = boss(&stub.url);
        let st = settings(&dir);
        let log = |_: &str| {};
        let c = consult(&st, &store, &w, "SYS", "USER", 1, &dir, &log);
        assert_eq!(c.text, "[{\"kind\":\"declare_done\"}]");
        assert_eq!(
            (c.tokens, c.prompt_tokens, c.completion_tokens, c.turns),
            (Some(120), Some(110), Some(10), Some(1))
        );
        // Tokens only from the native harness → priced with the declared
        // $10/M: 120 tokens = 1200 micro-USD, so the journal agrees with the
        // ledger's estimate for the `__director__` receipt.
        assert!(c.error.is_none() && c.cost_micros == Some(1_200), "{c:?}");
        let body: serde_json::Value =
            serde_json::from_str(&stub.bodies.lock().unwrap()[0]).unwrap();
        assert_eq!(body["model"], "gpt-4o");
        assert_eq!(
            body["messages"],
            json!([{"role":"system","content":"SYS"},{"role":"user","content":"USER"}])
        );
        assert!(body.get("tools").is_none(), "no tools offered: {body}");
        assert!(body.get("max_tokens").is_some(), "strict gateways need it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn builtin_consult_reports_tool_calls_empty_and_provider_errors() {
        let dir = std::env::temp_dir().join(format!("af-dir-prompt-err-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::new(dir.join("state"));
        let tool_call = (
            200,
            json!({"choices":[{"message":{"role":"assistant","content":null,"tool_calls":[{"id":"1","function":{"name":"bash","arguments":"{}"}}]}}],"usage":{"total_tokens":5}}).to_string(),
        );
        let empty = (
            200,
            json!({"choices":[{"message":{"role":"assistant"}}]}).to_string(),
        );
        let stub = Stub::spawn(vec![tool_call, empty, (500, "boom".into())]);
        let w = boss(&stub.url);
        let st = settings(&dir);
        let log = |_: &str| {};
        let c = consult(&st, &store, &w, "S", "U", 1, &dir, &log);
        assert_eq!(
            c.error.as_deref(),
            Some("harness: provider answered with tool calls although none were offered")
        );
        assert_eq!(c.tokens, Some(5));
        let c = consult(&st, &store, &w, "S", "U", 1, &dir, &log);
        assert_eq!(
            c.error.as_deref(),
            Some("harness: provider empty response (no text, no tool_calls)")
        );
        let c = consult(&st, &store, &w, "S", "U", 1, &dir, &log);
        assert!(
            c.error
                .as_deref()
                .unwrap_or("")
                .starts_with("harness: provider http 500"),
            "{c:?}"
        );
        assert!(c.text.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn memory_snippets_filter_by_project() {
        let dir = std::env::temp_dir().join(format!("af-dir-mem-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = crate::memory::store_file(&dir);
        let entries = json!({"entries": [
            {"id":"a","topic":"coverage gate","content":"never lower the floor","category":"decision","project":"agentflow","timestamp":"2026-11-28T00:00:00Z"},
            {"id":"b","topic":"other project","content":"never lower the floor","category":"insight","project":"elsewhere","timestamp":"2026-11-28T00:00:00Z"},
            {"id":"c","topic":"global note","content":"y","category":"pattern","project":"","timestamp":"2026-11-28T00:00:00Z"}
        ]});
        std::fs::write(&file, serde_json::to_vec_pretty(&entries).unwrap()).unwrap();
        let lookup =
            |k: &str| (k == "PI_MEMORY_STORE_DIR").then(|| dir.to_string_lossy().to_string());
        let got = memory_snippets(&lookup, "agentflow", "coverage gate", 10);
        assert!(got.iter().any(|e| e.topic == "coverage gate"), "{got:?}");
        assert!(got.iter().all(|e| e.project != "elsewhere"), "{got:?}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
