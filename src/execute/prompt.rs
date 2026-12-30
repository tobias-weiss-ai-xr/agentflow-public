//! Prompt rendering and the CLI consult plumbing (argv building, sandbox
//! wrapper, `consult_cli`).

use super::env::agent_env;
use super::task::kept_work_context;
use crate::config::{Settings, Worker};
use crate::state::Store;
use crate::subprocess::CmdOut;
use std::fs;
use std::path::Path;
use std::time::Duration;

/// Full agent child argv: optional sandbox wrapper prefix, then the CLI and
/// its arguments (sandbox layer 3; pure for testing).
/// Director consultation through a CLI worker (spec:
/// director/director-request-carries-the-campaign-state): the request
/// prompt is written to `<state dir>/prompts/director.md` and the worker
/// is spawned EXACTLY like a task attempt — command template or argv,
/// `sandbox_cmd`, agent env allowlist, `agent_timeout_s`, stall watchdog —
/// but with the repository root as cwd and NO worktree, gate or merge. The
/// model can only answer in text. Returns the raw `CmdOut`; lifting the
/// answer out of a `--mode json` stream is the caller's job
/// (`transcript::parse`).
#[allow(clippy::too_many_arguments)] // same consult plumbing, one more label
pub(crate) fn consult_cli(
    st: &Settings,
    store: &Store,
    worker: &Worker,
    label: &str,
    prompt: &str,
    round: u32,
    cwd: &Path,
    log: &dyn Fn(&str),
) -> CmdOut {
    // One prompt file per consultation (spec §3.2): `<label>-<n>.md` —
    // `director-<round>.md` for the director, `decide-<n>.md` for the
    // decision layer's decide worker (ADR-18).
    let name = format!("{label}-{round}.md");
    let prompt_path = std::path::absolute(store.prompt_dir().join(&name))
        .unwrap_or_else(|_| store.prompt_dir().join(&name));
    if let Some(parent) = prompt_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Err(e) = fs::write(&prompt_path, prompt) {
        log(&format!("director: write prompt: {e}"));
        return CmdOut {
            kind: crate::subprocess::CmdKind::NonZero,
            code: None,
            stdout: String::new(),
            stderr: format!("director: write prompt: {e}"),
        };
    }
    let using_command = worker.command.is_some();
    let (cmd, args) = match &worker.command {
        Some(tpl) => command_argv(tpl, &prompt_path),
        None => {
            let mut argv = spawn_argv(st, worker, &prompt_path).into_iter();
            let c = argv.next().unwrap_or_default();
            (c, argv.collect())
        }
    };
    let (env_pairs_static, env_allow) = agent_env(worker, &|k| std::env::var(k).ok());
    let env_pairs: Vec<(String, String)> = env_pairs_static
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    let env_mode = if using_command {
        crate::subprocess::EnvMode::Inherit
    } else {
        crate::subprocess::EnvMode::Allowlist(env_allow)
    };
    let stall = (st.agent_stall_s > 0).then(|| Duration::from_secs(st.agent_stall_s));
    log(&format!("-- director worker {} --", worker.name));
    crate::subprocess::run_with_stall(
        &cmd,
        &args,
        Some(cwd),
        &env_pairs,
        env_mode,
        Duration::from_secs(st.agent_timeout_s),
        stall,
    )
}

pub(crate) fn spawn_argv(st: &Settings, worker: &Worker, prompt_path: &Path) -> Vec<String> {
    let mut argv = st.sandbox_cmd.clone();
    argv.push(worker.cli.clone());
    argv.push("--provider".to_string());
    argv.push(worker.provider.clone());
    argv.push("--model".to_string());
    argv.push(worker.model.clone());
    // JSON output mode (r9-token-capture): ask the agent CLI for its JSON
    // Lines transcript so token usage can be captured (see `transcript`).
    // Placed with the other built-in flags — BEFORE the worker's own
    // `args` (same last-wins rule: a worker can still override the mode)
    // and never after the `-p @file` handoff. Text mode adds nothing, so
    // its argv stays byte-identical to the legacy one.
    if worker.output == "json" {
        argv.push("--mode".to_string());
        argv.push("json".to_string());
    }
    // spec: worker-context-memory-mcp — mcp:false is an explicit opt-OUT:
    // pi (af's first-class CLI) documents `--no-mcp`, so it rides with the
    // built-in flags — after `--model`/`--mode`, BEFORE the worker's own
    // `args` (same last-wins rule) and never after the `-p @file` handoff.
    // Other CLIs are untouched (ADR-1: af never invents flags for unmodeled
    // CLIs); absent/true add nothing, so legacy argv stays byte-identical.
    if worker.mcp == Some(false) && worker.cli == "pi" {
        argv.push("--no-mcp".to_string());
    }
    // STABLE POSITION (do not move silently): the worker's extra `args` go
    // AFTER `--model M` and BEFORE `-p @file`. After the built-in flags so a
    // caller can override anything the earlier argv set (most CLIs take the
    // last occurrence of a repeated flag); before `-p` so the prompt
    // handoff always stays LAST — no extra arg can displace or swallow the
    // prompt file the orchestrator rendered. Entries are passed through
    // verbatim (CLI-agnostic per ADR-1).
    argv.extend(worker.args.iter().cloned());
    argv.push("-p".to_string());
    argv.push(format!("@{}", prompt_path.display()));
    argv
}

/// Full agent argv for the `command` template path: `{prompt}` → absolute
/// prompt-file path, then run via the platform shell (`sh -c` / `cmd /C`).
/// Pure for testing.
pub(crate) fn command_argv(tpl: &str, prompt_path: &Path) -> (String, Vec<String>) {
    let rendered = tpl.replace("{prompt}", &prompt_path.display().to_string());
    let (shell, flag) = crate::gate::shell();
    (shell.to_string(), vec![flag, rendered])
}

/// Read the configured prompt template. A miss is reported, not swallowed: the
/// wo-finish launcher started `af run` from the World-Office checkout, the
/// legacy relative path `prompts/worker.md` did not exist there, and every
/// attempt then warned that "the template omits {{NOTES}}" — describing the
/// built-in fallback, never saying the author's file was never read.
pub(crate) fn read_prompt_template(path: &Path) -> crate::execute::error::Result<String> {
    fs::read_to_string(path).map_err(|e| {
        let cwd = std::env::current_dir()
            .map(|c| c.display().to_string())
            .unwrap_or_else(|_| "?".into());
        crate::execute::error::Error::Config(format!(
            "prompt template {} not readable ({e}; cwd {cwd}) — using the built-in template; \
             set AF_PROMPT_FILE or run from the af repo",
            path.display()
        ))
    })
}

/// Built-in prompt template used when `Settings.prompt_file` is unset
/// (missing/unreadable file ⇒ this constant). Carries every placeholder
/// (`{{TASK_ID}}`, `{{TASK_TITLE}}`, `{{SCOPE}}`, `{{ACCEPTANCE}}`,
/// `{{ACCEPT_CMD}}`, `{{MODEL}}`, `{{PROVIDER}}`) so a default-prompt agent
/// still sees its scope and the exact acceptance gate command. The native
/// harness (`cli: "builtin"` in `harness.rs`) exposes three builtin tools —
/// `bash` (platform shell via `gate::shell`), `write`, and `edit` — but the
/// template body stays tool-agnostic: CLI workers speak their own CLI, and
/// the builtin harness layers its own `SYSTEM_PROMPT` (which names those
/// tools) on top, so the tool surface lives in the harness, not here.
pub(crate) const DEFAULT_PROMPT: &str = r#"You are an autonomous coding agent working in a git worktree.

TASK ID: {{TASK_ID}}
TITLE: {{TASK_TITLE}}
ATTEMPT: {{ATTEMPT}} of {{MAX_ATTEMPTS}}
{{#SCOPE}}
Files you are allowed to modify:
{{SCOPE}}
{{/SCOPE}}
Acceptance criteria:
{{ACCEPTANCE}}

Acceptance gate command (run verbatim to verify this task):
{{ACCEPT_CMD}}

Work on TASK_ID only. Do not touch files outside the allowed scope.
{{#CONTEXT}}Task context:
{{CONTEXT}}
{{/CONTEXT}}
{{#NOTES}}Notes from the task's author:
{{NOTES}}
{{/NOTES}}
{{#MEMORY}}Persistent memory: use the memory_search/memory_store/memory_stats
tools to consult prior learnings before starting and to record durable
insights before finishing.
{{/MEMORY}}
{{#CONFLICT}}This is a merge-conflict retry: your earlier work is preserved on this
branch. Run `git rebase main`, resolve the conflicts named in the error
below (keep both sides), re-run the acceptance gate, and commit.
{{/CONFLICT}}{{PREVIOUS_ERROR}}
When done, make sure the acceptance criteria hold and your changes are
committed on the current branch."#;

/// Render the agent prompt for one task from the configured template
/// (missing file ⇒ built-in `DEFAULT_PROMPT`). Public as the pinned
/// contract surface for `tests/contract_prompt.rs` — every render path
/// must surface scope, id/title, and the exact gate command.
pub fn render_prompt(
    st: &Settings,
    task: &crate::config::Task,
    worker: &Worker,
    context: Option<&str>,
    attempt: u32,
    max_attempts: u32,
) -> String {
    render_prompt_with_kept_work(st, task, worker, context, attempt, max_attempts, None)
}

/// [`render_prompt`] plus the kept-work fact: `Some((branch, seeded))` when
/// the task has work preserved from an earlier attempt, where `seeded` says
/// whether the worktree was CUT at that branch (the work is present) or not
/// (the agent must restore it). `None` — every existing caller and the
/// default — renders no kept-work section at all.
pub fn render_prompt_with_kept_work(
    st: &Settings,
    task: &crate::config::Task,
    worker: &Worker,
    context: Option<&str>,
    attempt: u32,
    max_attempts: u32,
    kept_work: Option<(&str, bool)>,
) -> String {
    // A configured template wins; if it is unreadable/missing we fall back
    // to the built-in DEFAULT_PROMPT (which carries every placeholder).
    let custom = match read_prompt_template(&st.prompt_file) {
        Ok(t) => Some(t),
        Err(warning) => {
            eprintln!("af: warning: {warning}");
            None
        }
    };
    let template = custom.as_deref().unwrap_or(DEFAULT_PROMPT);
    let scope = if task.scope.is_empty() {
        "*".to_string()
    } else {
        task.scope.join("\n")
    };
    let acceptance = task
        .acceptance_prose
        .as_deref()
        .unwrap_or("(declared acceptance gate command)");
    // The EXACT shell command the acceptance gate will run (gate.rs) — the
    // agent must see it verbatim, not a prose paraphrase.
    let accept_cmd = task
        .accept
        .as_deref()
        .unwrap_or("(no acceptance gate command — manual task)");
    // Per-task crafted context (the operator's "mission" beyond the
    // acceptance prose): replaces `{{CONTEXT}}`; empty when the task
    // declares none. The `{{#CONTEXT}}…{{/CONTEXT}}` conditional section
    // drops entirely when unset.
    let task_context = task
        .context
        .as_ref()
        .map(crate::config::TaskContext::rendered);
    let has_context = task_context.as_ref().is_some_and(|c| !c.is_empty());
    // ADR-13 retry memory: the previous-attempts block. When the template
    // carries `{{PREVIOUS_ERROR}}` it is substituted INTO the token;
    // otherwise the block is appended at the end (legacy placement).
    // Attempt 1 has no block, so the token renders empty.
    let previous_error = context.unwrap_or("");
    // Kept work (spec: lifecycle/kept-work-is-named-in-the-retry-prompt):
    // rendered next to the previous-error block so a retry is told about the
    // archived work whether or not the error text mentions it.
    let kept_work = kept_work_context(kept_work).unwrap_or_default();
    // spec: worker-context-memory-mcp — attempt facts and capability
    // conditionals. `{{ATTEMPT}}`/`{{MAX_ATTEMPTS}}` orient a retry; the
    // `{{#CONFLICT}}` rebase section renders ONLY for a merge-conflict
    // retry (git's CONFLICT marker in the previous error — gate failures
    // and first attempts never see it); the `{{#MEMORY}}` capability
    // section renders ONLY for workers with `mcp: true`.
    let attempt_facts = attempt.to_string();
    let max_attempts_facts = max_attempts.to_string();
    let has_conflict = previous_error.contains("CONFLICT");
    let has_memory = worker.mcp == Some(true);
    let map = [
        ("{{TASK_ID}}", task.id.as_str()),
        ("{{TASK_TITLE}}", task.title.as_str()),
        ("{{SCOPE}}", &scope),
        ("{{ACCEPTANCE}}", acceptance),
        ("{{ACCEPT_CMD}}", accept_cmd),
        ("{{MODEL}}", worker.model.as_str()),
        ("{{PROVIDER}}", worker.provider.as_str()),
        ("{{CONTEXT}}", task_context.as_deref().unwrap_or("")),
        ("{{PREVIOUS_ERROR}}", previous_error),
        ("{{KEPT_WORK}}", kept_work.as_str()),
        ("{{ATTEMPT}}", attempt_facts.as_str()),
        ("{{MAX_ATTEMPTS}}", max_attempts_facts.as_str()),
        ("{{NOTES}}", task.notes.as_deref().unwrap_or("")),
    ];
    let mut out = template.to_string();
    for (k, v) in map {
        out = out.replace(k, v);
    }
    out = render_conditional_section(&out, "CONTEXT", has_context);
    out = render_conditional_section(&out, "CONFLICT", has_conflict);
    out = render_conditional_section(&out, "MEMORY", has_memory);
    let has_notes = task.notes.as_ref().is_some_and(|n| !n.trim().is_empty());
    out = render_conditional_section(&out, "NOTES", has_notes);
    out = strip_scope_markers(&out);

    // Hardening: a configured template that omits a placeholder would
    // silently drop the agent's file scope or acceptance gate (the exact
    // failure mode of the stray foreign template removed in f961ffe). Warn
    // on stderr and append the missing sections so scope/acceptance — and
    // the verbatim gate command — can never be silently dropped.
    if let Some(tpl) = &custom {
        let missing = |ph: &str| !tpl.contains(ph);
        if missing("{{SCOPE}}") {
            eprintln!(
                "af: warning: prompt template {} omits {{{{SCOPE}}}} — appending file scope",
                st.prompt_file.display()
            );
            out.push_str(&format!("\n\n## File scope (auto-appended)\n{scope}\n"));
        }
        if missing("{{ACCEPTANCE}}") {
            eprintln!(
                "af: warning: prompt template {} omits {{{{ACCEPTANCE}}}} — appending acceptance criteria",
                st.prompt_file.display()
            );
            out.push_str(&format!(
                "\n\n## Acceptance criteria (auto-appended)\n{acceptance}\n"
            ));
        }
        if missing("{{ACCEPT_CMD}}") {
            eprintln!(
                "af: warning: prompt template {} omits {{{{ACCEPT_CMD}}}} — appending gate command",
                st.prompt_file.display()
            );
            out.push_str(&format!(
                "\n\n## Acceptance gate command (auto-appended)\n{accept_cmd}\n"
            ));
        }
        if has_notes && missing("{{NOTES}}") {
            eprintln!(
                "af: warning: prompt template {} omits {{{{NOTES}}}} — appending task notes",
                st.prompt_file.display()
            );
            out.push_str(&format!(
                "\n\n## Notes (auto-appended)\n{}\n",
                task.notes.as_deref().unwrap_or("")
            ));
        }
        if has_context && !tpl.contains("{{CONTEXT}}") {
            eprintln!(
                "af: warning: prompt template {} omits {{{{CONTEXT}}}} — appending task context",
                st.prompt_file.display()
            );
            out.push_str(&format!(
                "\n\n## Task context (auto-appended)\n{}\n",
                task_context.as_deref().unwrap_or("")
            ));
        }
    }

    // PREVIOUS_ERROR fallback: a template WITHOUT the token (including the
    // built-in historical behaviour) still gets the failure block appended
    // at the end — attempt 1 has no block, so nothing is appended.
    if !previous_error.is_empty()
        && custom
            .as_ref()
            .is_none_or(|t| !t.contains("{{PREVIOUS_ERROR}}"))
    {
        out.push_str(previous_error);
    }

    // KEPT_WORK fallback: same rule — a template without the token still gets
    // the section appended, and a template with nothing kept gets nothing.
    if !kept_work.is_empty() && custom.as_ref().is_none_or(|t| !t.contains("{{KEPT_WORK}}")) {
        out.push_str(&kept_work);
    }

    out
}

/// Remove the literal `{{#SCOPE}}` / `{{/SCOPE}}` conditional markers from
/// a rendered prompt — they are template punctuation, not agent-visible
/// content, and used to leak verbatim into the rendered text. Lines that
/// consist solely of a marker are dropped entirely; inline occurrences are
/// replaced with the empty string. A trailing newline is preserved.
fn strip_scope_markers(rendered: &str) -> String {
    let mut out = rendered
        .lines()
        .filter(|l| {
            let t = l.trim();
            t != "{{#SCOPE}}" && t != "{{/SCOPE}}"
        })
        .map(|l| l.replace("{{#SCOPE}}", "").replace("{{/SCOPE}}", ""))
        .collect::<Vec<_>>()
        .join("\n");
    if rendered.ends_with('\n') {
        out.push('\n');
    }
    out
}

/// Fold a `{{#NAME}}…{{/NAME}}` conditional section of a rendered prompt.
/// When `active` the two marker tokens are removed and the section's
/// content kept (the image of `strip_scope_markers` for an extra marker);
/// when `inactive` the WHOLE region — markers and content — is dropped, so
/// a code path that has nothing to contribute cannot leave a half-empty
/// labelled section (e.g. a task declaring no context still renders a
/// clean `{{CONTEXT}}`-less prompt). Applied to the rendered text AFTER
/// placeholder substitution, so the map-replaced `{{CONTEXT}}` value is
/// what the section contains (or empty). An unbalanced marker pair keeps
/// the remainder verbatim minus the opening marker — a hostile template
/// must never crash the renderer.
fn render_conditional_section(rendered: &str, name: &str, active: bool) -> String {
    let open = format!("{{{{#{name}}}}}");
    let close = format!("{{{{/{name}}}}}");
    if active {
        rendered
            .lines()
            .filter(|l| {
                let t = l.trim();
                t != open && t != close
            })
            .map(|l| l.replace(&open, "").replace(&close, ""))
            .collect::<Vec<_>>()
            .join("\n")
            + if rendered.ends_with('\n') { "\n" } else { "" }
    } else {
        let mut out = String::new();
        let mut rest = rendered;
        loop {
            match rest.find(&open) {
                None => {
                    out.push_str(rest);
                    break;
                }
                Some(i) => {
                    out.push_str(&rest[..i]);
                    rest = &rest[i + open.len()..];
                    match rest.find(&close) {
                        // Unbalanced: keep everything after the open marker.
                        None => {
                            out.push_str(rest);
                            break;
                        }
                        Some(j) => {
                            // Consume through the END of the close marker's
                            // line (whole-line sections and inline ones
                            // both collapse cleanly to the next line).
                            let after = &rest[j + close.len()..];
                            rest = match after.find('\n') {
                                Some(k) => &after[k + 1..],
                                None => "",
                            };
                        }
                    }
                }
            }
        }
        out
    }
}
