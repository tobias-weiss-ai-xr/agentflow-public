//! The attempt pipeline: worktree -> prompt -> agent -> gate -> merge
//! (`execute_attempt`, remote dispatch, acceptance-gate runner).

use super::env::{agent_env, agent_home};
use super::gate::{gate_failure_reason, last_output_line};
use super::preserve::{cleanup, cleanup_after_preserved, json_log_body, preserve_and_note};
use super::prompt::{command_argv, render_prompt_with_kept_work, spawn_argv};
use super::scope::{changed_paths, scope_violations};
use super::task::{
    escalate_turns, failure_context, parse_accept_report, record_base_branch, record_merge_blocked,
    record_phase, reuse_opted_out, Spend, REUSE_DECLINE_PREFIX,
};
use super::worktree::{attempt_base_branch, materialize_worktree, merge_base, seed_from_archives};
use super::{AttemptProvenance, ExecCtx, Outcome};
use crate::config::Worker;
use crate::state::{now_ts, AttemptPhase, ContractVerdict, ParkedMerge};
use crate::subprocess::CmdOut;
use crate::{gate, worktree};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

pub(crate) fn execute_attempt(
    ctx: &ExecCtx,
    worker: &Worker,
    id: &str,
    attempt: u32,
    log_path: &Path,
    prov: &mut AttemptProvenance,
) -> (Outcome, Spend, Option<Vec<ContractVerdict>>) {
    // Attempt start: the no-change failure names how long the attempt ran.
    let attempt_start = std::time::Instant::now();
    let task = match ctx.cfg.by_id.get(id) {
        Some(t) => t,
        None => {
            return (
                Outcome::Failed(format!("unknown task {id}")),
                Spend::default(),
                None,
            )
        }
    };

    // Per-task agent timeout (spec: config/a-task-may-override-the-agent-
    // timeout): the ladder env > task > defaults > 3600. `ctx.st` already
    // carries env-else-`defaults` here (`with_config_defaults` ran at the
    // `run` entry), so the task's own declaration — when the env did not set
    // `AF_AGENT_TIMEOUT_S` explicitly — replaces it for THIS attempt. The
    // effective settings ride the same ctx the whole attempt reads, so the
    // native harness deadline, the CLI subprocess kill, the stall message
    // and the remote worker's `--timeout` all bound the attempt with ONE
    // consistent number. When the task declares nothing (the common case)
    // the ctx is reused untouched.
    let effective = ctx.st.with_task_timeout(task);
    let ctx: &ExecCtx = if effective.agent_timeout_s == ctx.st.agent_timeout_s {
        ctx
    } else {
        &ExecCtx {
            st: effective,
            ..ctx.clone()
        }
    };

    // Multi-repo (ADR-11): worktree, branch, and merge target the task's repo.
    let repo = ctx.cfg.repo_dir_for(task, &ctx.st.repo_dir);
    // Turn-cap continuation (spec: lifecycle/turn-cap-continuation-attempt):
    // the run loop arms this phase on a healthy capped attempt; the next
    // dispatch is a FRESH agent run whose prompt carries the prior attempt's
    // transcript tail. It must not degrade into a gate-only retry of the
    // durable capped branch (that would never invoke the agent). Keeping the
    // phase (instead of overwriting it with Spawned) also marks the
    // continuation attempt itself: if IT hits the cap, the loop sees the
    // phase and refuses a second continuation. RerunAgent resume semantics
    // are identical for both phases.
    let persisted = ctx.store.load();
    let is_continuation = persisted
        .get(id)
        .and_then(|s| s.phase.clone())
        .is_some_and(|p| p == AttemptPhase::TurnCapContinuation);
    let prior_context = if is_continuation {
        let raw = fs::read_to_string(log_path.with_extension("jsonl")).ok();
        raw.and_then(|s| {
            crate::transcript::previous_attempt_context(
                &s,
                crate::transcript::MAX_CONTINUATION_TURNS,
            )
        })
    } else {
        None
    };
    // Cost fix (gate flakes must not discard paid agent work): when the
    // agent's committed work is still durable on the attempt branch — a
    // previous attempt of this task failed ONLY at the gate — attach to
    // that branch and re-run just the gate. The agent is never invoked
    // again for work it already committed. A continuation is the exception:
    // it is a fresh agent run in a fresh worktree (spec).
    // The attempt's base branch start point: the branch pinned for the
    // task's repository (`repos.json` object form) when there is one, else
    // the checkout's current HEAD (spec: worktree/merge-target-is-pinned-
    // per-attempt). A pinned branch that does not exist fails the attempt
    // right here, through the worktree error path.
    let pinned = ctx.cfg.repo_branch(&task.repo);
    // Kept work (spec: lifecycle/turn-cap-continuation-attempt,
    // lifecycle/interrupted-work-is-kept-and-resumed): when the task has an
    // archive whose committed work the CURRENT scope covers, the attempt
    // branch starts at ITS TIP, so the paid work is present in the worktree
    // instead of being re-derived. Scope-gated, never pre-gated (the
    // acceptance gate judges the result like any other commit).
    let seed = seed_from_archives(
        &repo,
        &ctx.st.branch_prefix,
        id,
        &task.scope,
        pinned.as_deref(),
    );
    // The archive is actually CUT into the worktree only when (a) there is an
    // in-scope seed AND (b) this is a turn-cap continuation OR the operator
    // did not opt out of reuse. A TURN-CAP CONTINUATION is always seeded: it
    // is the SAME paid run being finished, never a new purchase (spec:
    // lifecycle/turn-cap-continuation-attempt — pinned under AF_NO_REUSE by
    // native_failure_keeps_branch_durable_for_gate_only_retry). A PLAIN fresh
    // attempt under AF_NO_REUSE stays genuinely fresh from the pinned base:
    // the opt-out means "never reuse persisted work", and cutting the archive
    // in would smuggle it back in — the archive is still NAMED in the prompt
    // with a restore instruction, so nothing is lost.
    let use_seed = seed.is_some() && (is_continuation || !reuse_opted_out());
    let seed_start = if use_seed {
        seed.as_ref().map(|s| s.branch.as_str())
    } else {
        None
    };
    let (wt, reused) = if is_continuation {
        match worktree::create_from(
            &repo,
            &ctx.st.worktree_root,
            id,
            &ctx.st.branch_prefix,
            seed_start.or(pinned.as_deref()),
        ) {
            Ok(w) => (w, false),
            Err(e) => return (Outcome::Failed(e), Spend::default(), None),
        }
    } else {
        match materialize_worktree(
            &repo,
            &ctx.st.worktree_root,
            id,
            &ctx.st.branch_prefix,
            pinned.as_deref(),
            seed_start,
        ) {
            Ok(w) => w,
            // Typed error (task dg-improve-errors): the Outcome keeps its
            // historical String payload — the message is verbatim.
            Err(e) => return (Outcome::Failed(e.to_string()), Spend::default(), None),
        }
    };
    let wt_path = &wt.path;
    // Base branch of THIS attempt (spec: worktree/merge-target-is-pinned-
    // per-attempt): the pinned branch, else the checkout's current branch
    // observed when the worktree was cut. Recorded in the task's run-state
    // entry (`base_branch`) BEFORE the agent spawns, so a restart's resume
    // merge targets exactly this branch. A gate-only retry keeps the
    // recorded value — its branch was cut from it; only the gate re-runs.
    let base_branch = match (
        reused,
        ctx.store.load().get(id).and_then(|s| s.base_branch.clone()),
    ) {
        (true, Some(b)) => b,
        _ => match attempt_base_branch(&ctx.cfg, task, &repo) {
            Ok(b) => {
                record_base_branch(ctx, id, &b);
                b
            }
            Err(e) => {
                cleanup(&repo, &wt);
                return (Outcome::Failed(e.to_string()), Spend::default(), None);
            }
        },
    };
    // Provenance (spec: state/receipt-provenance): the merge-target commit
    // the attempt branch was cut from — the merge base, taken BEFORE the
    // merge. Recorded whether the attempt later merges, fails at the gate,
    // or fails earlier: the branch existed, so its base is known.
    prov.base_commit = merge_base(wt_path, &base_branch);
    // Token usage lifted out of the agent's JSON transcript, when the
    // worker opted into json output mode. Every failure path that did not
    // run the agent reports `None`.
    // What the attempt spent, parsed from the CLI's JSON transcript
    // (json output mode). Once the agent has run, this is the cost ledger's
    // record of the attempt, so EVERY failure from here on must carry it: a
    // scope violation, a gate failure or a merge conflict still spent it —
    // and those are the most expensive failures of all.
    let mut spend = Spend::default();
    // Effect sandwich, boundary 1 (commit intent BEFORE the effect): the
    // attempt is live — worktree ready, agent about to spawn. A crash from
    // here resumes as RerunAgent (the agent's outcome is not durable yet).
    if !is_continuation {
        record_phase(ctx, id, AttemptPhase::Spawned);
    }

    let log = std::cell::RefCell::new(
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path)
            .map_err(|e| e.to_string()),
    );
    // RefCell keeps `append` a plain `Fn`, so the native harness can log
    // through it (`harness::run` takes `&dyn Fn(&str)`). `Fn` ⇒ `FnMut`,
    // so every existing `&mut append` call site below is unchanged.
    let mut append = |s: &str| {
        if let Ok(f) = log.borrow_mut().as_mut() {
            let _ = writeln!(f, "{s}");
        }
    };
    append(&format!(
        "== attempt {attempt} on worker {} ({}) ==",
        worker.name, worker.model
    ));

    if reused {
        // Gate-only retry: the agent's committed work on the attempt branch
        // IS the durable AgentDone evidence (journaled below) — the agent
        // step is skipped entirely so a gate flake never re-pays for it.
        append("-- gate-only retry on committed agent work --");
    } else {
        // 1) Render + write prompt.
        let mut prompt = {
            let mut context = failure_context(&ctx.store.load_receipts(), id, attempt);
            // Reuse-decline verdict (GitHub #6): a pre-dispatch reuse that
            // declines the archived branch records its evidence — gate exit
            // status + bounded tail — in the READY task's `last_error` with
            // the `reuse rejected` prefix and NO receipt (no attempt was
            // spent). Surface that recorded verdict in the dispatched
            // prompt's previous-error section, so the agent that replaces
            // the declined archive sees WHY the kept work was rejected.
            // Receipt-derived context wins when an earlier attempt already
            // provides the block; the decline then rides the next render.
            if context.is_none() {
                if let Some(declined) = ctx
                    .store
                    .load()
                    .get(id)
                    .and_then(|s| s.last_error.as_deref())
                    .filter(|e| e.starts_with(REUSE_DECLINE_PREFIX))
                {
                    context = Some(format!(
                        "\n\n## Why the archived work was declined\n{declined}\n"
                    ));
                }
            }
            // Kept work: the seed cut this worktree (the work is present),
            // or an archive exists that this worktree does NOT contain (the
            // agent must restore it). Either way the prompt says so. Owned
            // here so the borrowed &str below outlives the render call.
            // `use_seed` is FALSE when the worktree could not (or — under
            // AF_NO_REUSE — must not) be cut at the archive, so the archive
            // is then named with a restore instruction, never as "already in
            // your worktree".
            let owned_kept = if use_seed {
                seed.as_ref().map(|s| (s.branch.clone(), true))
            } else if let Some(s) = seed.as_ref() {
                Some((s.branch.clone(), false))
            } else {
                // Not seeded: name the newest archive anyway, so the
                // agent is told the work exists instead of restarting.
                let branches = worktree::archived_branches(&repo, &ctx.st.branch_prefix);
                worktree::newest_archived_branch(&branches, &ctx.st.branch_prefix, id)
                    .map(|b| (b, false))
            };
            let kept = owned_kept.as_ref().map(|(b, seeded)| (b.as_str(), *seeded));
            render_prompt_with_kept_work(
                &ctx.st,
                task,
                worker,
                context.as_deref(),
                attempt,
                ctx.cfg.defaults.max_attempts,
                kept,
            )
        };
        if let Some(c) = prior_context.as_deref() {
            prompt.push_str("\n\n");
            prompt.push_str(c);
        }
        // Absolute: the prompt path crosses the process boundary into the
        // agent's cwd (a worktree) — a relative state_dir would point at a
        // path that doesn't exist there (gitignored state, e.g.).
        let prompt_path = std::path::absolute(ctx.store.prompt_dir().join(format!("{id}.md")))
            .unwrap_or_else(|_| ctx.store.prompt_dir().join(format!("{id}.md")));
        let _ = fs::create_dir_all(ctx.store.prompt_dir());
        if let Err(e) = fs::write(&prompt_path, &prompt) {
            cleanup(&repo, &wt);
            return (
                Outcome::Failed(format!("cannot write prompt: {e}")),
                Spend::default(),
                None,
            );
        }

        // 2) Agent CLI dispatch — two shapes:
        //    a) worker.command set (GOWORKER parity): `{prompt}` → absolute
        //       prompt path, run via the platform shell inside the worktree
        //       with the inherited environment (user-authored template,
        //       same trust class as acceptance gates).
        //    b) legacy argv: cli --provider P --model M [-m json] [args]
        //       -p @file, allowlisted env (sandbox layer 1).
        let using_command = worker.command.is_some();
        let native = worker.cli == crate::harness::BUILTIN;
        let (agent_cmd, agent_args) = match &worker.command {
            Some(tpl) => command_argv(tpl, &prompt_path),
            None => {
                let mut argv = spawn_argv(&ctx.st, worker, &prompt_path).into_iter();
                let c = argv.next().unwrap_or_default();
                (c, argv.collect())
            }
        };
        let (env_pairs_static, env_allow) = agent_env(worker, &|k| std::env::var(k).ok());
        // Convert static pairs to owned for subprocess compatibility
        let mut env_pairs: Vec<(String, String)> = env_pairs_static
            .into_iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        // Per-attempt scratch home (spec: lifecycle/agent-homes-are-per-attempt-
        // scratch): the agent's $HOME is its own directory, not the
        // orchestrator's. Injected as a VALUE pair so it overrides whatever
        // the allowlist would have read from the orchestrator's environment.
        if let Some(pair) = agent_home(&ctx.st, id, attempt) {
            env_pairs.push(pair);
        }
        // The command template path runs a shell, which needs PATH (it
        // resolves the configured binary by name) — and it is trusted
        // user-authored config, so it rides the inherited environment.
        let env_mode = if using_command {
            crate::subprocess::EnvMode::Inherit
        } else {
            crate::subprocess::EnvMode::Allowlist(env_allow)
        };
        append("-- agent --");
        // Native harness (ADR-14): the loop runs INSIDE af; every tool call
        // is logged by the harness itself. Its outcome synthesizes the SAME
        // CmdKind contract as a CLI child, so all downstream handling
        // (work integrity, gate, merge, retry memory) is byte-identical.
        //
        // Remote host (spec: remote-worker-second-dev-host): a native worker
        // with `host` set runs the SAME agent loop on another machine over
        // ssh (`af remote-work`). The worktree, acceptance gate and merge
        // stay on the orchestrator; the attempt branch travels via the
        // worker's `exchange_remote` (a git remote both sides share). The
        // host is only required to run the agent loop: git, cargo and the
        // model gateway. This is how development spreads over several hosts.
        let agent_out = if native && worker.host.is_some() {
            let ro = dispatch_remote_worker(
                ctx,
                worker,
                task,
                id,
                attempt,
                &prompt,
                &repo,
                &wt,
                &mut append,
            );
            match ro {
                Ok((out, remote_spend)) => {
                    spend.tokens = remote_spend.tokens;
                    spend.turns = remote_spend.turns;
                    spend.prompt_tokens = remote_spend.prompt_tokens;
                    spend.completion_tokens = remote_spend.completion_tokens;
                    out
                }
                Err(reason) => {
                    let kept =
                        preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
                    cleanup_after_preserved(&repo, &wt, &kept);
                    return (
                        Outcome::Failed(format!("remote host: {reason}{kept}")),
                        spend,
                        None,
                    );
                }
            }
        } else if native {
            let out = crate::harness::run(
                worker,
                &prompt,
                wt_path,
                &ctx.st,
                escalate_turns(
                    &ctx.store.load_receipts(),
                    id,
                    attempt,
                    // The cap this attempt would get WITHOUT escalation (worker
                    // or task): the bound must sit above it, not above None.
                    Some(crate::harness::effective_max_turns(
                        worker,
                        &ctx.st,
                        task.max_turns,
                    )),
                ),
                &task.scope,
                task.readonly,
                &append,
                // The per-attempt scratch home, so the harness's own tool
                // calls see the agent's private home (spec:
                // lifecycle/agent-homes-are-per-attempt-scratch).
                agent_home(&ctx.st, id, attempt),
            );
            append(&format!(
                "harness: stop={:?} turns={} tokens={}",
                out.stop, out.turns, out.total_tokens
            ));
            spend.tokens = Some(out.total_tokens);
            spend.turns = Some(out.turns);
            spend.prompt_tokens = out.prompt_tokens;
            spend.completion_tokens = out.completion_tokens;
            spend.cost_micros = out.cost_micros;
            crate::subprocess::CmdOut {
                kind: out.stop.cmd_kind(),
                code: if out.stop == crate::harness::Stop::Normal {
                    Some(0)
                } else {
                    None
                },
                stdout: out.final_text,
                stderr: out.error.unwrap_or_default(),
            }
        } else {
            // Stall watchdog (agent CLI ONLY — git and gate calls stay on plain
            // `run`: a silent gate is not necessarily a stalled one, and their
            // timeout contracts are pinned by tests): 0 = disabled, exactly the
            // legacy total-timeout-only behaviour.
            let stall = if ctx.st.agent_stall_s == 0 {
                None
            } else {
                Some(Duration::from_secs(ctx.st.agent_stall_s))
            };
            crate::subprocess::run_with_stall(
                &agent_cmd,
                &agent_args,
                Some(wt_path),
                &env_pairs,
                env_mode,
                Duration::from_secs(ctx.st.agent_timeout_s),
                stall,
            )
        };
        // Native failures return early with the PRECISE reason (`harness: …`)
        // on the receipt, reusing the same preserve-and-note machinery: the
        // paid-for work lands on the archive branch exactly like a CLI
        // failure. T-AF-PRESERVE: when that archive reported work kept, the
        // attempt branch itself is left durable too (only the worktree dir
        // goes), so the next attempt attaches as a gate-only retry and never
        // re-pays the agent. The legacy `agent exited …` message below stays
        // byte-identical for CLI workers.
        if native && !agent_out.passed() {
            let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
            cleanup_after_preserved(&repo, &wt, &kept);
            let reason = if agent_out.stderr.is_empty() {
                format!("harness failed ({:?})", agent_out.kind)
            } else {
                agent_out.stderr.clone()
            };
            return (Outcome::Failed(format!("{reason}{kept}")), spend, None);
        }
        // JSON output mode (r9-token-capture): the stream is telemetry,
        // not the log — render it for the human and lift the token usage
        // out of it. Text mode keeps the raw combined stream, byte-identical
        // to the legacy behaviour.
        let body = if worker.output == "json" {
            // The raw JSONL transcript is what a turn-cap continuation reads
            // for its `previous-attempt-context` tail (the log is the RENDERED
            // stream, deliberately not re-parsed as JSON).
            let _ = fs::write(log_path.with_extension("jsonl"), &agent_out.stdout);
            let t = crate::transcript::parse(&agent_out.stdout);
            if let Some(u) = t.usage {
                spend.tokens = Some(u.total_tokens);
                spend.cost_micros = u.cost_micros;
            }
            json_log_body(&t, &agent_out.stdout, &agent_out.stderr)
        } else {
            agent_out.combined()
        };
        if !body.is_empty() {
            append(&body);
        }
        if !agent_out.passed() {
            // A non-zero exit is NOT proof of no work: the agent may have
            // committed its finished edits and then died on the LAST model
            // request (transport failures — e.g. vllm "Duplicate tool call
            // id" — crash the agent after its work is already durable).
            // The acceptance gate is the judge, not the exit code. Only a
            // zero-commit exit is a real failure. Committed work falls
            // through to the normal commit_all/ahead/scope/gate/merge path
            // below; a gate failure then keeps the branch for a gate-only
            // retry (existing behaviour), so nothing is lost. The base is
            // the attempt's own (`base_branch`), not whatever the checkout
            // is on now.
            let committed_ahead = worktree::commits_ahead(&repo, &base_branch, &wt.branch)
                .ok()
                .unwrap_or(0)
                > 0;
            if !committed_ahead {
                // Preserve the paid-for committed (and any dirty) work before
                // the cleanup that follows this failure: a stall-watchdog kill,
                // the total timeout, and any non-zero exit land here, and a
                // worker that committed before it stalled must not lose its
                // work. Best-effort — `None` leaves the message unchanged.
                let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
                cleanup(&repo, &wt);
                // Same single failure path, distinct diagnosis: a stall names
                // the configured window (it is a different disease than "ran
                // out of total time"); a silent agent is named as such; every
                // other failure keeps the historical "agent exited …" shape
                // that callers match on, now carrying the agent's LAST output
                // line so `classify_failure` sees the real cause (`Request
                // was aborted`) rather than the exit wrapper alone.
                let reason = if agent_out.kind == crate::subprocess::CmdKind::Stalled {
                    format!(
                        "agent stalled: produced no output for {}s (stall window, AF_AGENT_STALL_S={}); killed before agent_timeout_s={}",
                        ctx.st.agent_stall_s,
                        ctx.st.agent_stall_s,
                        ctx.st.agent_timeout_s
                    )
                } else {
                    let exit = agent_out
                        .code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "-".into());
                    match last_output_line(&agent_out) {
                        // ponytail: Stalled/Timeout kills snapshot output
                        // best-effort; `last_output_line` is still honest
                        // (whatever was captured) for those kinds too.
                        Some(line) => format!(
                            "agent exited {:?} (code {exit}); last output: {line}",
                            agent_out.kind
                        ),
                        None => format!(
                            "agent produced no output (exit {exit}) after {}s",
                            attempt_start.elapsed().as_secs()
                        ),
                    }
                };
                // The spend was real (and captured) even though the attempt
                // failed — the receipt is the cost ledger.
                return (Outcome::Failed(format!("{reason}{kept}")), spend, None);
            }
            append(&format!(
                "-- agent exited non-zero but committed work ahead of {base_branch:?}; judging committed work --"
            ));
        }
    }

    // Readonly tasks: investigation-only — the deliverable is the agent's
    // normal stop itself. No acceptance gate, no merge, no "no change"
    // failure (a readonly agent produces no committed task work by
    // construction; for a CLI worker any committed work stays on the
    // attempt branch). Anything the agent left is preserved by the standard
    // archive path before cleanup.
    if task.readonly {
        append("-- readonly task: agent stopped normally; done without gate or merge --");
        let _ = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
        cleanup(&repo, &wt);
        return (Outcome::Merged, spend, None);
    }

    // 2a) WORK INTEGRITY (r13): make the agent's work durable BEFORE it is
    // judged, then refuse to call a zero-commit attempt "merged".
    //
    // An agent that exits 0 without committing leaves its edit in the dirty
    // worktree only: `changed_paths` (three-dot diff) sees nothing, so the
    // scope check passes vacuously; the gate runs in the worktree and sees
    // the dirty file; but the merge command `git merge --no-ff <branch>`
    // answers "Already up to date" (the branch tip IS the base) and exits 0
    // — a FALSE GREEN that reports a merge which carried nothing, after
    // which cleanup destroys the agent's work. Committing here first means
    // the scope check, the gate and the merge all judge EXACTLY the same
    // committed tree instead of the gate judging the worktree while the
    // merge carries nothing. The same fix closes the scope-enforcement
    // bypass: an uncommitted out-of-scope edit is now visible to the check.
    // The base every check measures against is the ATTEMPT's base branch
    // (pinned, or observed at worktree-cut time) — never whatever the
    // checkout happens to be on now (spec: worktree/merge-target-is-pinned-
    // per-attempt).
    {
        // Durable first. A commit failure (e.g. a pre-commit hook rejected
        // the work) fails the attempt rather than judging a tree we could
        // not make durable. No `--no-verify`: the operator's hooks are
        // theirs to run.
        if let Err(e) = worktree::commit_all(
            wt_path,
            &format!("af: {id} attempt {attempt} — agent left uncommitted work"),
        ) {
            let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
            cleanup(&repo, &wt);
            return (
                Outcome::Failed(format!(
                    "cannot commit the agent's uncommitted work: {e}{kept}"
                )),
                spend,
                None,
            );
        }
        // NO CHANGE IS NOT SUCCESS. `Merged` is the harness's claim that the
        // base now contains the agent's work; with zero commits beyond the
        // base there is nothing to contain. Whether the goal is ALREADY
        // satisfied is the acceptance gate's call, not the commit count's —
        // the zero-commit arm below runs it in the untouched worktree (spec:
        // lifecycle/an-attempt-that-produces-no-change-is-not-merged). A task
        // that genuinely needs no change is a `manual: true` task; the
        // "already merged by an earlier attempt whose Done was lost" case
        // with the work IN the base is additionally caught before dispatch
        // (the loop's already-landed check), so it usually never reaches
        // here at all.
        let ahead = match worktree::commits_ahead(&repo, &base_branch, &wt.branch) {
            Ok(n) => n,
            Err(e) => {
                let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
                cleanup(&repo, &wt);
                return (Outcome::Failed(format!("{e}{kept}")), spend, None);
            }
        };
        if ahead == 0 && !task.verify {
            // NO CHANGE IS NOT SUCCESS — but the GATE, not the commit count,
            // decides whether the goal is already satisfied (spec:
            // lifecycle/an-attempt-that-produces-no-change-is-not-merged).
            // The untouched worktree is byte-identical to the base, so the
            // gate judged here judges the BASE. Pass: the task is done
            // WITHOUT a merge — outcome `Verified` (a `verified` receipt
            // with `commit: None` and the gate proof) and a log line naming
            // the base as already satisfied. Fail: the zero-commit reason
            // followed by the gate's failure tail, exactly like an ordinary
            // gate failure. A gateless task (manual, or no `accept`) keeps
            // the historical no-change failure — there is nothing left to
            // verify the base with.
            record_phase(ctx, id, AttemptPhase::AgentDone);
            let zero_commit = format!(
                "agent produced no change: 0 commits ahead of {base_branch} after {}s",
                attempt_start.elapsed().as_secs()
            );
            append(&format!("-- {zero_commit}"));
            match run_acceptance_gate(ctx, task, wt_path, prov, &mut append) {
                Some(gate_out) if gate_out.passed() => {
                    append(&format!(
                        "-- agent produced no change: gate passes on {base_branch} — already satisfied"
                    ));
                    // Effect sandwich, boundary 3: the gate passed; nothing
                    // is merged (there is nothing TO merge), so this is the
                    // last boundary before the `Verified` outcome.
                    record_phase(ctx, id, AttemptPhase::GatePassed);
                    cleanup(&repo, &wt);
                    return (Outcome::Verified, spend, None);
                }
                Some(gate_out) => {
                    cleanup(&repo, &wt);
                    return (
                        Outcome::Failed(format!(
                            "{zero_commit}; {}",
                            gate_failure_reason(
                                task.accept.as_deref(),
                                gate_out.code,
                                &gate_out.combined(),
                                ""
                            )
                        )),
                        spend,
                        None,
                    );
                }
                // No gate to run (manual / gateless task): a zero-commit
                // attempt cannot prove the goal satisfied — the
                // historical failure stands.
                None => {
                    cleanup(&repo, &wt);
                    return (Outcome::Failed(zero_commit), spend, None);
                }
            }
        }
    }

    // 2b) Scope enforcement: the prompt's "do not touch files outside the
    // allowed scope" is now an enforced contract. The agent's committed
    // change must stay within `task.scope` (empty scope means any file).
    // Checked BEFORE the durable AgentDone boundary and BEFORE merge, so a
    // violating change can never reach the base branch AND a crash after the
    // check cannot resume into a merge that skips it. Runs on BOTH paths —
    // reused work must re-prove its scope before it can merge. Diffed
    // against the ATTEMPT's base branch (pinned, or observed at cut time).
    {
        let changed = match changed_paths(wt_path, &base_branch) {
            Ok(c) => c,
            Err(e) => {
                let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
                cleanup(&repo, &wt);
                return (Outcome::Failed(format!("{e}{kept}")), spend, None);
            }
        };
        let violations = scope_violations(&changed, &task.scope);
        if !violations.is_empty() {
            append(&format!(
                "-- scope violation: {} (allowed: {})",
                violations.join(", "),
                task.scope.join(", ")
            ));
            // Preserve the paid-for committed work under an archived name
            // before the cleanup that follows this failure — the receipt
            // names exactly what was saved. Archiving is a courtesy: when it
            // yields `None` the message is unchanged.
            let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
            cleanup(&repo, &wt);
            return (
                Outcome::Failed(format!(
                    "attempt edited files out of scope: {} (allowed: {}){kept}",
                    violations.join(", "),
                    task.scope.join(", ")
                )),
                spend,
                None,
            );
        }
    }

    // Effect sandwich, boundary 2 (commit outcome AFTER the effect): the
    // agent exited 0, its change is committed on the attempt branch, and it
    // is within scope. From here on, a resume must NEVER re-invoke the agent.
    record_phase(ctx, id, AttemptPhase::AgentDone);

    // 3) Acceptance gate (skipped for manual tasks).
    if let Some(gate_out) = run_acceptance_gate(ctx, task, wt_path, prov, &mut append) {
        if !gate_out.passed() {
            let mut kept = String::new();
            if reused {
                // The reused agent work failed the gate a SECOND time:
                // drop the branch so the NEXT attempt is a full agent
                // run. This bounds the optimisation to at most one
                // cheap gate re-run, so genuinely wrong agent work is
                // still recoverable. The work the retry was built to
                // preserve is archived BEFORE it is dropped — the
                // receipt names exactly where it survives.
                kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
                cleanup(&repo, &wt);
            } else {
                // The agent succeeded and its change is committed
                // (AgentDone above); a gate failure may be a flake.
                // Remove ONLY the worktree dir — the branch keeps the
                // paid-for work durable for a gate-only retry.
                append("-- gate failed; keeping committed branch for gate-only retry --");
                worktree::remove_worktree_only(&repo, &wt);
            }
            return (
                Outcome::Failed(gate_failure_reason(
                    task.accept.as_deref(),
                    gate_out.code,
                    &gate_out.combined(),
                    &kept,
                )),
                spend,
                None,
            );
        }
        // Effect sandwich, boundary 3 (commit outcome AFTER the gate
        // effect): only the merge remains — resume re-runs it
        // idempotently without touching agent or gate.
        record_phase(ctx, id, AttemptPhase::GatePassed);
    }

    // 4) Merge (serialized per repo; never force-push).
    if task.verify {
        // Verify task: the gate already passed (or the agent stopped and
        // produced no committed change). The branch is NEVER merged — it is
        // archived under `<branch>-rejected-<now>` so the work survives for
        // recovery while the base branch stays clean. The receipt outcome is
        // `verified`, and per-contract verdicts from an optional
        // `accept_report.json` ride the receipt.
        append("-- verify passed; archiving branch (no merge) --");
        let contracts = parse_accept_report(wt_path);
        if let Some(c) = &contracts {
            append(&format!(
                "-- accept_report: {} --",
                c.iter()
                    .map(|v| format!("{}={}", v.contract, v.verdict))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        let _ = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
        cleanup(&repo, &wt);
        return (Outcome::Verified, spend, contracts);
    }
    let msg = format!("af: {} — {}", task.id, task.title);
    let merge_commit =
        match worktree::merge_onto(&repo, &wt.branch, &base_branch, &ctx.merge_locks, &msg) {
            Ok(commit) => commit,
            Err(e) => {
                if !worktree::merge_conflict(&e) {
                    // BLOCKED MERGE (spec:
                    // worktree/a-blocked-merge-parks-the-attempt): a
                    // non-conflict refusal — dirty target, checkout on
                    // another branch, untracked collision, hook refusal —
                    // is not a verdict on the work. Park it: journal the
                    // phase WITH the park payload (worker, model, spend,
                    // wall clock, provenance, per-contract verdicts —
                    // everything the eventual `merged` receipt needs, in
                    // ONE atomic save), keep branch AND worktree under
                    // their own names (no `rejected-` archive, no
                    // cleanup), spend no attempt. `execute_task` writes NO
                    // receipt; the loop retries ONLY the merge.
                    let contracts = parse_accept_report(wt_path);
                    record_merge_blocked(
                        ctx,
                        id,
                        &e,
                        ParkedMerge {
                            worker: worker.name.clone(),
                            model: worker.model.clone(),
                            tokens: spend.tokens,
                            turns: spend.turns,
                            prompt_tokens: spend.prompt_tokens,
                            completion_tokens: spend.completion_tokens,
                            cost_micros: spend.cost_micros,
                            wall_clock_s: attempt_start.elapsed().as_secs_f64(),
                            base_commit: prov.base_commit.clone(),
                            gate: prov.gate.clone(),
                            contracts,
                            reason: e.clone(),
                            // The merge retry is due no earlier than
                            // `retry_delay_s` after THIS try (the loop
                            // refreshes the due time at every re-park).
                            due_ts: now_ts().saturating_add(ctx.cfg.defaults.retry_delay_s),
                        },
                    );
                    append(&format!(
                        "-- merge blocked: {e}; parked — no attempt spent, merge is retried"
                    ));
                    return (Outcome::MergeBlocked(e), spend, None);
                }
                append(&format!("-- merge failed: {e}"));
                // The agent's committed work is real even though the merge failed;
                // keep a copy under an archived name before the cleanup removes the
                // branch. The receipt names exactly what was preserved. Archiving is
                // a courtesy: when it yields `None` the message is unchanged.
                let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
                cleanup(&repo, &wt);
                return (Outcome::Failed(format!("{e}{kept}")), spend, None);
            }
        };
    // BELT AND BRACES (r13): `Merged` is a claim that the base contains the
    // attempt's work. Prove the branch tip really is an ancestor of the
    // base before making the claim; a discrepancy is reported as a failure
    // rather than a merge that did not happen. Verified BEFORE cleanup,
    // which deletes the branch being checked. The branch still carries the
    // work, so it is preserved exactly like every other failure path.
    if !crate::run::branch_merged_into_head(&repo, &wt.branch) {
        let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
        cleanup(&repo, &wt);
        return (
            Outcome::Failed(format!(
                "merge of {} reported success but the base does not contain it{kept}",
                wt.branch
            )),
            spend,
            None,
        );
    }
    // The check above compares against HEAD, which is only meaningful when HEAD is a
    // branch OTHER than the task's own. World-Office lesson (2026-12-11): a worker left
    // the main checkout on `tf/<task>`, so HEAD == the merged branch, the ancestor check
    // passed tautologically, and the campaign's real base never advanced — an operator
    // later saw `git push origin main` report "Everything up-to-date". Say so plainly
    // instead of claiming a merge the base did not receive.
    if crate::run::branch_is_task_branch(&repo, &wt.branch) {
        let kept = preserve_and_note(&repo, &wt, &base_branch, id, attempt, &mut append);
        cleanup(&repo, &wt);
        return (
            Outcome::Failed(format!(
                "merged into the checkout's own task branch {} — the main checkout is not on \
                 the campaign base, so the base did NOT advance and a later `git push` of it \
                 would report up-to-date. Check the checkout onto the base and re-run.{kept}",
                wt.branch
            )),
            spend,
            None,
        );
    }
    append("-- merged --");
    // Provenance (spec: state/receipt-provenance): the merge commit that
    // brought the attempt's work into the merge target.
    prov.commit = Some(merge_commit);
    // Per-contract verdicts ride the merged receipt too: the gate wrote
    // accept_report.json in the worktree root; read it BEFORE cleanup (which
    // deletes the worktree dir). Absent/unparseable report -> None, exactly
    // like the verify path - the file is optional detail, never authority.
    let contracts = parse_accept_report(wt_path);
    cleanup(&repo, &wt);
    (Outcome::Merged, spend, contracts)
}

/// Dispatch a native worker's agent loop to its `host` over ssh (the
/// remote-worker second-dev-host path). Returns the same `(CmdOut, Spend)`
/// contract a local `harness::run` synthesizes, so every downstream step
/// (work integrity, gate, merge, retry memory) is byte-identical.
///
/// The host runs `af remote-work` with the prompt on stdin: it checks out the
/// attempt branch at the shared base, runs the same agent loop, commits, and
/// pushes the branch to `exchange_remote`. We then fetch that branch into our
/// own worktree and fast-forward it; the gate and merge run here, on the
/// orchestrator, exactly as for a local worker. The host only needs the agent
/// loop's toolchain (git, cargo, the model gateway) — not the gate's.
#[allow(clippy::too_many_arguments)] // flat attempt transport bundle, see `execute_attempt`
fn dispatch_remote_worker(
    ctx: &ExecCtx,
    worker: &Worker,
    task: &crate::config::Task,
    id: &str,
    attempt: u32,
    prompt: &str,
    repo: &Path,
    wt: &worktree::Worktree,
    append: &mut dyn FnMut(&str),
) -> crate::execute::error::Result<(crate::subprocess::CmdOut, Spend)> {
    use crate::execute::error::Error;
    use crate::subprocess::{run_with_stall_input, CmdOut, EnvMode};
    use std::time::Duration;

    let host = worker.host.clone().unwrap_or_default();
    let host_repo = worker
        .host_repo
        .clone()
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| {
            Error::Validation(format!(
                "worker {} has a host but no host_repo",
                worker.name
            ))
        })?;
    let exchange = worker
        .exchange_remote
        .clone()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "origin".to_string());
    // The model gateway as addressed FROM the gate host (a local litellm is
    // 127.0.0.1 locally but a LAN IP from a second box).
    let host_api_base = worker
        .host_api_base
        .clone()
        .filter(|v| !v.trim().is_empty())
        .or_else(|| worker.api_base.clone())
        .unwrap_or_default();
    // The base the host builds its worktree from: the branch pinned for the
    // task's repository when there is one, else the orchestrator's current
    // checkout branch (the same ref the local worktree would fork from).
    let base = attempt_base_branch(&ctx.cfg, task, repo)
        .map_err(|e| Error::Git(format!("cannot determine base branch: {e}")))?;

    // The ssh argv: `ssh [prefix] <host> af remote-work --task ...`. ssh_cmd is
    // a whitespace-split prefix (for non-default ports/keys); the prompt rides
    // stdin, so nothing here is quote-sensitive.
    let ssh_prefix: Vec<String> = worker
        .ssh_cmd
        .clone()
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.split_whitespace().map(str::to_string).collect())
        .unwrap_or_else(|| vec!["ssh".to_string()]);
    // ssh_prefix[0] is the binary (run below via cmd); the rest are its
    // options (-p/-i/...), then the host, then the remote command.
    // The remote command travels to ssh as a SINGLE argv string (the remote
    // shell parses it). ssh argv = [ssh options..., host, "<full command>"].
    // Match the local native path exactly: the remote agent gets the ESCALATED
    // turn cap (escalate_turns reads prior receipts) so a turn-capped retry
    // re-paid for the same work still escalates, byte-identical to local.
    let max_turns = escalate_turns(
        &ctx.store.load_receipts(),
        id,
        attempt,
        Some(crate::harness::effective_max_turns(
            worker,
            &ctx.st,
            task.max_turns,
        )),
    )
    .unwrap_or_else(|| crate::harness::effective_max_turns(worker, &ctx.st, task.max_turns));
    // ssh does NOT forward arbitrary env to the remote shell (SendEnv is off by
    // default), so the API key must ride the remote command string itself - a
    // shell `export` in front of the command, quoted with Rust {:?} so the
    // value survives the remote shell's word-splitting. Only the declared key
    // is ever forwarded (same sandbox discipline as a local spawn).
    let key_prefix = match worker.api_key_env.as_ref() {
        Some(k) => match std::env::var(k) {
            // Single-quoted for the REMOTE shell: an API key must not be
            // word-split or glob-expanded; the only character that breaks a
            // single-quoted shell literal is a single quote (keys do not
            // contain one; a key that did would need the ''\x27'' escape,
            // which we refuse to guess at).
            Ok(v) if !v.is_empty() => format!("export {k}='{}'; ", v),
            _ => String::new(),
        },
        None => String::new(),
    };
    // The agentflow binary on the host (must be built FOR the host OS — never
    // copied across; host_af names the path, default the host's PATH `af`).
    let host_af = worker
        .host_af
        .clone()
        .filter(|v| !v.trim().is_empty())
        .unwrap_or_else(|| "af".to_string());
    let mut remote_cmd = format!("{}{} remote-work --task {id} --branch {} --base {} --exchange {} --repo {} --api-base {} --model {} --max-turns {} --timeout {}", key_prefix, host_af, wt.branch, base, exchange, host_repo, host_api_base, worker.model, max_turns, ctx.st.agent_timeout_s);
    if let Some(k) = worker.api_key_env.clone() {
        remote_cmd.push_str(&format!(" --api-key-env {}", k));
    }
    if task.readonly {
        remote_cmd.push_str(" --readonly");
    }
    for sc in &task.scope {
        remote_cmd.push_str(&format!(" --scope {}", sc));
    }
    let mut args: Vec<String> = ssh_prefix[1..].to_vec();
    args.push(host.clone());
    args.push(remote_cmd);
    let ssh_bin = ssh_prefix
        .first()
        .cloned()
        .unwrap_or_else(|| "ssh".to_string());
    let timeout = Duration::from_secs(ctx.st.agent_timeout_s + 300);
    let stall = if ctx.st.agent_stall_s == 0 {
        None
    } else {
        Some(Duration::from_secs(ctx.st.agent_stall_s))
    };
    // Forward ONLY the API key env the worker declared (sandbox layer 1, same
    // as a local spawn): the host's af reads it for harness::run.
    let mut env: Vec<(String, String)> = Vec::new();
    if let Some(k) = worker.api_key_env.clone() {
        if let Ok(v) = std::env::var(&k) {
            if !v.is_empty() {
                env.push((k, v));
            }
        }
    }
    let out = run_with_stall_input(
        &ssh_bin,
        &args,
        None,
        &env,
        EnvMode::Inherit,
        timeout,
        stall,
        Some(prompt.as_bytes()),
    );
    let body = out.combined();
    if !body.is_empty() {
        append(&body);
    }

    if !out.passed() {
        // Parse the verdict detail if the host got far enough to emit one.
        let detail = body
            .lines()
            .filter_map(|l| l.trim().strip_prefix("REMOTE_VERDICT:"))
            .next_back()
            .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok())
            .and_then(|v| v.get("detail").and_then(|d| d.as_str()).map(str::to_string))
            .unwrap_or_else(|| format!("ssh exited {:?} ({:?})", out.code, out.kind));
        return Err(Error::Subprocess(format!(
            "remote agent unreachable/failed: {detail}"
        )));
    }

    // Fetch the host's attempt branch into a TEMP ref (fetching into the
    // local branch would target the checked-out branch - git refuses that),
    // then fast-forward the worktree to it. The local worktree was created at
    // the same base, so the fetched tip is strictly ahead; ff-only is the
    // safety check (never clobber local work).
    let branch = wt.branch.clone();
    // dst is a refs/ namespace (never a checked-out branch, never under
    // refs/remotes where git enforces fast-forward on branch-tracking refs).
    // Drop any stale ref first so the fetch is always a fresh placement.
    let fetch_ref = format!("refs/wo/remote-fetch/{branch}");
    let _ = std::process::Command::new("git")
        .args(["update-ref", "-d", &fetch_ref])
        .current_dir(repo)
        .output();
    let fetch = std::process::Command::new("git")
        .args(["fetch", &exchange, &format!("{branch}:{fetch_ref}")])
        .current_dir(repo)
        .output()
        .map_err(Error::Io)?;
    if !fetch.status.success() {
        return Err(Error::Git(format!(
            "git fetch into {fetch_ref} failed: {}",
            String::from_utf8_lossy(&fetch.stderr)
        )));
    }
    // The worktree branch was just created at the shared base (or re-created
    // this attempt); the host's tip is the authoritative attempt result.
    // reset --hard adopts it (a ff-only merge would refuse if a prior attempt
    // left a divergent commit at the same position).
    let ff = std::process::Command::new("git")
        .args(["reset", "--hard", &fetch_ref])
        .current_dir(&wt.path)
        .output()
        .map_err(Error::Io)?;
    if !ff.status.success() {
        return Err(Error::Git(format!(
            "reset worktree to {fetch_ref} failed: {}",
            String::from_utf8_lossy(&ff.stderr)
        )));
    }

    // Parse the host verdict (its last REMOTE_VERDICT: line).
    let verdict = body
        .lines()
        .filter_map(|l| l.trim().strip_prefix("REMOTE_VERDICT:"))
        .next_back()
        .and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok());

    // Synthesize the SAME CmdOut contract the local native path produces, so the
    // downstream `committed_ahead` fall-through judges this remote work exactly as
    // it judges local: a turn-capped agent that PUSHED its work is not a failure -
    // the acceptance gate is the judge, not the exit code. Only a genuinely broken
    // transport (no verdict at all) returns here as an Err (the branch was never
    // pushed, so there is nothing for the gate to see).
    let verdict = verdict.ok_or_else(|| {
        Error::Subprocess(
            "no REMOTE_VERDICT from the host - the ssh session died before the agent finished (nothing was pushed)".to_string(),
        )
    })?;
    let pushed = verdict
        .get("pushed")
        .and_then(|x| x.as_bool())
        .unwrap_or(false);
    if !pushed {
        return Err(Error::Subprocess(format!(
            "remote agent did not push its branch ({}): {}",
            verdict.get("stop").and_then(|s| s.as_str()).unwrap_or("?"),
            verdict
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or("no error detail")
        )));
    }
    let (tokens, turns, pt, ct) = (
        verdict.get("total_tokens").and_then(|x| x.as_u64()),
        verdict
            .get("turns")
            .and_then(|x| x.as_u64())
            .map(|x| x as u32),
        verdict.get("prompt_tokens").and_then(|x| x.as_u64()),
        verdict.get("completion_tokens").and_then(|x| x.as_u64()),
    );
    let stop = match verdict.get("stop").and_then(|s| s.as_str()) {
        Some(s) if s.starts_with("Normal") => crate::harness::Stop::Normal,
        Some(s) if s.starts_with("TurnCap") => crate::harness::Stop::TurnCap,
        Some(s) if s.starts_with("Timeout") => crate::harness::Stop::Timeout,
        Some(s) if s.starts_with("ProviderError") => crate::harness::Stop::ProviderError,
        _ => crate::harness::Stop::Normal,
    };
    append(&format!(
        "harness (remote): stop={:?} turns={} tokens={}",
        stop,
        turns.unwrap_or(0),
        tokens.unwrap_or(0)
    ));
    let sp = Spend {
        tokens,
        turns,
        prompt_tokens: pt,
        completion_tokens: ct,
        cost_micros: None,
    };
    Ok((
        CmdOut {
            kind: stop.cmd_kind(),
            code: if stop == crate::harness::Stop::Normal {
                Some(0)
            } else {
                None
            },
            stdout: String::new(),
            stderr: verdict
                .get("error")
                .and_then(|e| e.as_str())
                .unwrap_or_default()
                .to_string(),
        },
        sp,
    ))
}

/// Run the task's acceptance gate in `wt_path` — the ONE place that knows
/// the env (`st.gate_env`), the timeout (`accept_timeout_s`) and the replay
/// flag. Shared by the post-agent gate and the zero-commit
/// already-satisfied check so both judge the worktree identically (spec:
/// lifecycle/an-attempt-that-produces-no-change-is-not-merged). Logs
/// `-- gate --` plus the gate's combined output through `append`, and
/// records the proof of THIS gate run on `prov` (spec:
/// state/receipt-provenance) whether the gate passes or fails. Returns
/// `None` when the task has no gate to run (`manual`, or no `accept`
/// command): the caller keeps its no-gate behaviour.
fn run_acceptance_gate(
    ctx: &ExecCtx,
    task: &crate::config::Task,
    wt_path: &Path,
    prov: &mut AttemptProvenance,
    append: &mut dyn FnMut(&str),
) -> Option<CmdOut> {
    if task.manual {
        return None;
    }
    let accept = task.accept.as_deref()?;
    append("-- gate --");
    // One verdict per commit per run (spec:
    // lifecycle/a-gate-verdict-is-remembered-per-commit-for-the-run): the
    // pre-dispatch reuse path may already have judged THIS commit, and asking
    // again has no new information in it. The remembered answer is rendered
    // exactly as a fresh gate would be, so the receipt, the failure class and
    // the prompt are unchanged — only the wall-clock differs. The reuse path
    // records and never consults, so a flaky gate is never frozen here.
    let sha = crate::worktree::head_sha(wt_path).ok();
    let remembered = sha
        .as_ref()
        .and_then(|sha| ctx.gate_verdicts.get(&task.id, sha));
    let gate_out = match remembered {
        Some(hit) => {
            append(&format!(
                "-- gate verdict remembered for {} (exit {}): --",
                sha.as_deref().unwrap_or("?"),
                hit.exit
                    .map(|e| e.to_string())
                    .unwrap_or_else(|| "-".into())
            ));
            if !hit.tail.is_empty() {
                append(&hit.tail);
            }
            CmdOut {
                kind: if hit.passed() {
                    crate::subprocess::CmdKind::Success
                } else {
                    crate::subprocess::CmdKind::NonZero
                },
                code: hit.exit,
                stdout: String::new(),
                stderr: hit.tail.clone(),
            }
        }
        None => {
            let out = gate::run_accept(
                accept,
                wt_path,
                &ctx.st.gate_env,
                Duration::from_secs(ctx.cfg.defaults.accept_timeout_s),
                task.gate_replay,
            );
            // NOT recorded: an attempt's own gate is the judgment for ITS
            // commit, and a flaky gate can answer differently the next time
            // the same commit is asked about. Only the pre-dispatch reuse
            // path records (see `reuse_archived_branch`), which is the one
            // case where a later question is provably the same question.
            out
        }
    };
    // Provenance (spec: state/receipt-provenance): the proof of THIS gate
    // run rides the receipt whether the gate passes or fails.
    prov.gate = Some(gate::gate_proof(&gate_out));
    let out_lines = gate_out.combined();
    if !out_lines.is_empty() {
        append(&out_lines);
    }
    Some(gate_out)
}
