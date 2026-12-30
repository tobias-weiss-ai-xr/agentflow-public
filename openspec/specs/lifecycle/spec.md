# lifecycle Specification

## Purpose
TBD - created by archiving change rust-orchestrator. Update Purpose after archive.

## Requirements

### Requirement: Execute pipeline

For each task attempt, `af` SHALL: create a git worktree on a fresh branch; render a prompt from the task template; spawn the agent CLI with `--provider <p> --model <m> -p @<prompt-file>`; if the agent succeeds, run the acceptance gate; if the gate passes, merge the branch to the base branch; otherwise record failure/retry. When an attempt fails after the agent has committed work — a non-zero exit, a stall-watchdog kill, the total agent timeout, a scope violation, an acceptance-gate failure, or a merge conflict — `af` SHALL preserve that committed work on an archived branch (`<branch>-rejected-<now>`) rather than destroying it with cleanup, and SHALL name that branch in the failure reason (so the receipt carries it). Archiving is best-effort and can never fail the attempt. In addition to archiving a copy, when a NATIVE agent failure (turn cap, timeout, provider error) leaves committed work behind, `af` SHALL leave the attempt branch itself durable — dropping only the worktree, never the branch — so the next attempt attaches to that branch as a gate-only retry (`-- gate-only retry on committed agent work --`) and never re-pays the agent. The at-most-one-gate-rerun bound applies: if that gate-only retry fails the gate a second time, `af` SHALL archive the work and drop the branch so the following attempt is a full fresh agent run.

#### Scenario: happy path

WHEN the agent exits 0 and the acceptance gate exits 0
THEN the task branch is merged to the base branch and the task reaches `done`.

#### Scenario: gate failure

WHEN the agent exits 0 but the gate exits non-zero
THEN the task is marked `failed` (or retried), never merged.

#### Scenario: agent failure

WHEN the agent CLI exits non-zero
THEN the attempt fails without running the gate and without merging.

#### Scenario: native failure keeps the attempt branch durable

WHEN a NATIVE agent attempt (turn cap, timeout, or provider error) fails after committing in-scope work, and `preserve_and_note` reports a kept archive, and the gate then passes on the retry
THEN the attempt branch is left durable (only the worktree is dropped), the next attempt attaches as a gate-only retry (`-- gate-only retry on committed agent work --`), the agent is never re-invoked, the archived `-rejected-` copy is still made and survives, and the retried work merges. A second gate failure on that retry archives the work and drops the branch, so the following attempt is a fresh agent run (at most one cheap gate re-run).

#### Scenario: native failure with no committed work cleans up

WHEN a NATIVE agent attempt fails with nothing to keep (`preserve_and_note` reports no archive)
THEN the attempt branch and its worktree are both removed exactly as before the durable-branch behaviour.

### Requirement: Subprocess execution contract

All subprocesses (agent, gate, git) SHALL run through one helper that captures stdout/stderr, applies a hard timeout, kills the process tree on timeout or abort, and classifies the result by exit code (success / non-zero / killed-by-us / missing-binary). No subprocess SHALL outlive the orchestrator.

#### Scenario: timeout kills

WHEN a gate exceeds its timeout
THEN the process is killed, the attempt fails, and no merge happens.

### Requirement: Prompt rendering

A task prompt SHALL be rendered from the configured prompt template — `prompts/worker.md` by default, or the file named by `AF_PROMPT_FILE` — with the task's `title`, `id`, `scope`, `acceptance_prose`, and `context` substituted, and written to a file passed to the agent CLI. The `{{CONTEXT}}` placeholder SHALL be replaced with the task's context (empty when the task declares none); a `{{#CONTEXT}}…{{/CONTEXT}}` conditional section in the template SHALL drop entirely when the task declares no context and render otherwise. For attempt ≥ 2, the rendered prompt SHALL also include a "Previous attempts" block listing this task's earlier failed attempts (attempt number + error line) so the agent avoids repeating them: when the template carries the `{{PREVIOUS_ERROR}}` token the block is substituted into it, otherwise it is appended to the prompt. Attempt 1 SHALL render without the block (the `{{PREVIOUS_ERROR}}` token, if any, renders empty). A configured template that omits `{{CONTEXT}}` for a task that declares context SHALL have the context appended as a "Task context" section (with a warning), so crafted context is never silently dropped. The template file SHALL be re-read for every rendered prompt, so an edited template takes effect on the next attempt without a restart.

The render SHALL additionally substitute the attempt facts: `{{ATTEMPT}}` with the 1-based attempt number and `{{MAX_ATTEMPTS}}` with the campaign's `defaults.max_attempts`. A `{{#CONFLICT}}…{{/CONFLICT}}` conditional section SHALL render only when the task's previous error text carries git's `CONFLICT` marker (a merge-conflict retry); first attempts and gate-failure retries SHALL drop the section entirely. A `{{#MEMORY}}…{{/MEMORY}}` conditional section SHALL render only when the assigned worker enables memory/MCP access (`mcp: true`); every other worker SHALL drop the section entirely. These rules apply to every template — built-in default and configured alike.

#### Scenario: template substitution

WHEN a task with title and acceptance prose is dispatched
THEN the rendered prompt file contains the task title and acceptance prose.

#### Scenario: task context is injected

GIVEN a task declaring `context: "read docs/CONVENTIONS.md first"`
WHEN the prompt renders from a template containing `{{CONTEXT}}`
THEN the rendered prompt contains that exact context in place of the placeholder.

#### Scenario: conditional context section vanishes when unset

GIVEN a template containing `{{#CONTEXT}}Remember:{{CONTEXT}}{{/CONTEXT}}`
WHEN a task without context renders
THEN neither `{{#CONTEXT}}`, `{{CONTEXT}}`, nor the surrounding section text appears in the prompt.

#### Scenario: a task-context template that omits the placeholder is repaired

GIVEN a task with context and a custom template that contains no `{{CONTEXT}}`
WHEN the prompt renders
THEN the context appears as an appended `## Task context` section and a warning names the template.

#### Scenario: retry prompt names the earlier failure

GIVEN attempt 1 of task A failed with an agent exit code
WHEN attempt 2 renders its prompt
THEN the prompt contains a previous-attempts entry for attempt 1.

#### Scenario: first attempt has no history block

GIVEN a task dispatching its first attempt
WHEN the prompt renders
THEN no previous-attempts block appears (and the `{{PREVIOUS_ERROR}}` token, if any, renders empty).

#### Scenario: custom template is selected per campaign

GIVEN `AF_PROMPT_FILE` names a template that is otherwise complete but omits the exact gate command
WHEN a prompt renders
THEN the template is used and the auto-append hardening still adds the missing gate command section.

#### Scenario: attempt facts render on every attempt

GIVEN a campaign with `defaults.max_attempts: 3`
WHEN attempt 1 and attempt 2 of a task render
THEN the prompts carry `{{ATTEMPT}}` substituted as `1` and `2` respectively, and `{{MAX_ATTEMPTS}}` substituted as `3`.

#### Scenario: conflict guidance only for merge-conflict retries

GIVEN a template with a `{{#CONFLICT}}…{{/CONFLICT}}` section
WHEN a first attempt renders, and when a retry whose previous error is an agent exit code renders
THEN the section text is absent from both prompts; WHEN a retry whose previous error is `merge of tf/A failed: ... CONFLICT ...` renders
THEN the section text appears.

#### Scenario: memory guidance only for memory-enabled workers

GIVEN a template with a `{{#MEMORY}}…{{/MEMORY}}` section
WHEN the prompt renders for a worker with `mcp: true`
THEN the section text appears; WHEN it renders for a worker without `mcp`, or with `mcp: false`
THEN the section text is absent.

### Requirement: Gate replay contract

Every task SHALL carry a `gate_replay` flag that defaults to `true`, and `af`
SHALL export the effective decision to the acceptance gate as the environment
variable `AF_GATE_REPLAY` (`1` when replay is on, `0` when a task opts out).
The legacy name `TF_GATE_REPLAY` SHALL still be exported with the same value for
existing gates. This lets a user-authored acceptance gate detect a resumed or
replayed run and stay idempotent.

#### Scenario: gate_replay defaults to true

WHEN a task omits `gate_replay`
THEN the loaded task has `gate_replay == true`.

#### Scenario: explicit opt-out parses

WHEN a task declares `"gate_replay": false`
THEN the loaded task has `gate_replay == false`.

#### Scenario: replay decision reaches the gate

WHEN the acceptance gate runs
THEN `AF_GATE_REPLAY` is exported to the gate process as `1` when replay is on and `0` when it is off, and the legacy `TF_GATE_REPLAY` carries the same value.

### Requirement: Prompt placeholder guarantee

Every agent-prompt render path SHALL emit the task's file scope and the exact
acceptance gate command, and SHALL leak no unresolved `{{...}}` placeholder or
conditional marker. A configured template that omits `{{SCOPE}}`,
`{{ACCEPTANCE}}` or `{{ACCEPT_CMD}}` SHALL be reported on stderr and repaired
by appending the missing sections; a template that cannot be read SHALL fall
back to the built-in default. An empty scope SHALL render as the `*` wildcard.

#### Scenario: every render path carries scope and gate command

WHEN a prompt renders from the built-in default, a complete custom template, or a hostile template that omits the placeholders
THEN the output contains every scope path, the task id and title, and the exact `accept` command verbatim.

#### Scenario: no placeholder leaks

WHEN any render path produces a prompt
THEN the output contains no `{{` token, because substituted placeholders and conditional markers are both removed.

#### Scenario: hostile template is repaired

WHEN a custom template omits `{{SCOPE}}`, `{{ACCEPTANCE}}` and `{{ACCEPT_CMD}}`
THEN `af` warns on stderr and appends auto-filled scope, acceptance and gate-command sections.

#### Scenario: empty scope renders the wildcard

WHEN a task declares no scope entries
THEN the rendered prompt shows `*` for the file scope.

### Requirement: Attempt work is durable before it is judged

Before an attempt is judged, `af` SHALL make the agent's work durable on the
attempt branch. When the agent exits 0 leaving uncommitted changes in its
worktree, `af` SHALL stage and commit those changes on the attempt branch
(without passing `--no-verify`, so the operator's git hooks still run) so the
scope check, the acceptance gate and the merge all judge exactly the same
committed tree. If that commit fails, the attempt SHALL fail with a reason
naming the commit error; a tree that cannot be made durable SHALL NOT be
judged or merged.

#### Scenario: dirty worktree is committed before judging

WHEN the agent exits 0 leaving uncommitted work in its worktree
THEN the work is committed on the attempt branch before the scope check, the gate and the merge, and a passing attempt merges with the change present in the base branch's committed tree.

#### Scenario: an uncommittable tree fails the attempt

WHEN the agent's uncommitted work cannot be committed
THEN the attempt fails with a reason naming the commit error and no merge happens.

### Requirement: An attempt that produces no change is not merged

`af` SHALL count the commits the attempt branch carries beyond the base branch after the agent's work is made durable and BEFORE the scope check. Such an attempt SHALL NOT be reported as merged. For a non-verify task with a count of zero, `af` SHALL run the task's acceptance gate in the attempt worktree without invoking an agent again: when the gate passes, the task's goal is already satisfied on the base — the task reaches `done`, the receipt outcome is `verified` (never `merged`), `commit` is `None`, the receipt carries the gate proof, and the log states that the base already satisfies the gate; when the gate fails, the attempt fails with the zero-commit reason followed by the gate's failure tail, exactly as a gate failure, and the task does not reach `done`. Before reporting an attempt as merged, `af` SHALL verify that the attempt branch tip is an ancestor of the base branch, and SHALL fail the attempt naming the discrepancy when it is not.

#### Scenario: zero-commit attempt fails, never merged

WHEN the agent exits 0 but the attempt branch carries zero commits beyond the base branch
AND the acceptance gate does not pass on the untouched worktree
THEN the task does not reach `done`, the receipt outcome is `failed`, and the failure reason names the zero-commit condition and carries the gate's failure tail.

#### Scenario: zero-commit attempt whose gate passes is done, never merged

WHEN the agent exits 0 but the attempt branch carries zero commits beyond the base branch
AND the acceptance gate passes on the untouched worktree
THEN the task reaches `done`, the receipt outcome is `verified` with `commit: null` and the gate proof, the receipt outcome is not `merged`, and the log states that the base already satisfies the gate.

#### Scenario: a reported merge is verified in the base

WHEN the attempt's merge succeeds
THEN `af` verifies the attempt branch tip is an ancestor of the base branch before reporting the attempt as merged.

### Requirement: Verify tasks

A task with `verify: true` SHALL treat its acceptance gate as the SOLE
deliverable: the task succeeds when the gate exits 0, whether or not the agent
produced any committed change. The zero-commit failure SHALL NOT apply to a
verify task — a verify task may pass having committed nothing. A verify task
SHALL NEVER merge its branch to the base; on success `af` SHALL archive the
branch under `<branch>-rejected-<now>` and SHALL record the receipt outcome as
`verified`. On failure the receipt SHALL record the failure as normal, and the
branch SHALL be archived for retry exactly as a non-verify attempt. An optional
`accept_report.json` in the worktree root (`{"C-M1":"pass", ...}`) SHALL be
parsed best-effort into per-contract verdicts stored on the receipt, surfaced
in `status --json` (the `verify`, `verdict` and `contracts` fields) and seeded
into retry prompts as a `failing contracts:` line in the "Previous attempts"
block; a report that is absent or unparsable SHALL NOT fail the attempt.
The same `accept_report.json` is parsed on the merged path — its verdicts
ride the merged receipt's `contracts` field and surface in `status --json`
(a merge is a success, so there is no retry prompt to seed). Validation SHALL
reject a task that declares `verify` together with `manual` or `readonly`, or
that declares `verify` without an `accept` gate.

#### Scenario: verify task passes and archives

GIVEN a `verify: true` task whose acceptance gate is the sole deliverable
WHEN the gate exits 0, even if the agent committed nothing
THEN the branch is archived as `<branch>-rejected-<now>` and never merged, and the receipt records `outcome: "verified"`.

#### Scenario: verify task's acceptance report rides the receipt sorted by key

GIVEN a `verify: true` task whose acceptance gate exits 0 and writes an `accept_report.json` with a per-contract verdict map
THEN the per-contract verdicts are parsed best-effort onto the `verified` receipt's `contracts` field, sorted by contract key (a `BTreeMap` order), and a missing or unparsable report does not fail the attempt.

#### Scenario: status --json surfaces the verify verdict and contracts

GIVEN a `verify: true` task that reached `done` with `outcome: "verified"`
WHEN `af status --json` is rendered
THEN the task's object carries `verify: true`, `verdict: "verified"`, and the per-contract `contracts` array (sorted by contract key); a `verify: true` task that failed the gate surfaces `verify: true` with `verdict: "failed"` and an empty `contracts` array.

#### Scenario: verify task gate fails

GIVEN a `verify: true` task whose acceptance gate exits non-zero
THEN the receipt records the failure (never `verified`), the branch is archived for retry, and no merge happens.

#### Scenario: a merged task's gate writes an acceptance report

GIVEN a non-verify task whose acceptance gate writes `accept_report.json` and exits 0
WHEN the attempt merges
THEN the per-contract verdicts are parsed best-effort onto the merged receipt's `contracts` field and surfaced in `status --json`, and a missing or unparsable report does not fail the merge.

### Requirement: Pre-dispatch reuse of an archived branch

When a task becomes ready and a worker is about to be picked/dispatched,
`af run` SHALL FIRST look for an archived rejected branch for that task in
its repository (`<branch_prefix>/<id>-rejected-<ts>`, with an optional `-<n>`
collision suffix) and select the NEWEST by PARSING the numeric `<ts>` (then
the `<n>` suffix) and never by git's output order or committer dates. It
SHALL re-validate that branch against the task's CURRENT scope and gate
exactly as `af recover` does, reusing the same enforcement helpers: (a)
SCOPE — every path the archived branch changes relative to the merge base
with the base branch MUST be covered by the task's CURRENT `scope` (an empty
scope means any file); (b) GATE — unless the task is `manual`, the
acceptance gate MUST pass on the checked-out archived branch, including the
task's `gate_replay`. When it qualifies, `af run` SHALL merge it with the
message `af: <id> — <title>`, set the task to `Done` with phase `GatePassed`,
consume (delete) the archived branch, and take NO agent dispatch for it. The
gate remains the SOLE arbiter, so reuse can only ever save money and never
accept work a fresh attempt would have had to redo. When the newest archive
is out of scope or fails the gate, `af run` SHALL leave the archived branch
in place for `af clean`/a later `af recover` and fall through to the normal
agent dispatch, without retrying THAT SAME branch again in the same run, and
SHALL log the reason at most once per candidate archive. A SPECIFIC archive SHALL be
judged (scope + gate) at most once per run, and the task SHALL be reconsidered
for pre-dispatch reuse whenever a NEWER archive appears in the same run —
including an archive produced by a failed attempt in that same run (a native
failure archives its work before cleanup, and the retry dispatch must
re-validate it instead of re-buying the work from a fresh agent). The one
exception is a task whose LAST attempt was JUDGED by the acceptance gate —
its gate ran and failed on the work; a gate-infrastructure failure (the gate
could not evaluate the work, see the state spec) is NOT such a verdict: that work
was already judged by the gate this run, so its same-run archive SHALL NOT be
re-validated in a loop — pre-dispatch reuse SHALL decline and burn the task's
same-run consideration so the NEXT attempt is a FRESH agent run (the
fresh-attempt fallback is the scheduling spec's business, and is what keeps a
SECOND gate failure from starving). No `last_error` (first dispatch) keeps
today's semantics: a pre-seeded archive may be reused without a failing
attempt. Reuse SHALL
NOT fire for a task with no archive, a task already `Done`, or when
`AF_NO_REUSE=1` is set (the operator's explicit escape hatch for a clean
re-run). Reuse SHALL NOT append
a receipt: the attempt that produced the archive already has one, and reuse
is not a new attempt. The temporary worktree SHALL be removed on every path.

#### Scenario: an in-scope archive is reused without an agent

GIVEN a ready task whose CURRENT scope covers the archived branch's change
and whose CURRENT gate passes on it
WHEN `af run` dispatches the task
THEN the archive is merged, the task reaches `done`, the archived branch is
deleted, and no agent is invoked.

#### Scenario: an out-of-scope archive falls through to the agent

GIVEN a ready task with an archived branch whose change includes a file the
task's CURRENT scope does not cover
WHEN `af run` dispatches the task
THEN the archived branch survives and the run dispatches the agent normally.

#### Scenario: a gate-failing archive falls through to the agent

GIVEN a ready task with an archived branch that fails the task's CURRENT
acceptance gate
WHEN `af run` dispatches the task
THEN the archived branch survives and the run dispatches the agent normally.

#### Scenario: a same-run failed attempts archive is revalidated

GIVEN a task whose first attempt commits in-scope work and then fails natively (turn cap, timeout, provider error) in the SAME run, archiving `tf/<id>-rejected-<attempt>-<ts>`, and the attempt count is below `max_attempts`
WHEN the task next becomes ready in the same run
THEN pre-dispatch reuse re-validates that archive (scope + gate) and merges it — the task reaches `done` with `failed, recovered` receipts and no second agent is dispatched.

#### Scenario: a gate-failed attempt is NOT revalidated (fresh-attempt fallback)

GIVEN a task whose LAST attempt failed at the acceptance gate, archiving `tf/<id>-rejected-<attempt>-<ts>` (a second gate failure on a gate-only retry)
WHEN the task next becomes ready in the same run
THEN pre-dispatch reuse declines (the task's same-run consideration is burned) and the run dispatches a FRESH agent — receipts `failed, failed, merged` with no reuse of the gate-rejected archive, exactly the scheduling spec's fallback.

#### Scenario: AF_NO_REUSE opts out

GIVEN `AF_NO_REUSE=1` and a ready task with a reusable archived branch
WHEN `af run` dispatches the task
THEN the archive is not reused and the agent is dispatched normally.

#### Scenario: a gate-infrastructure failure keeps the archive salvageable

- GIVEN a task whose LAST attempt failed because the acceptance gate could not evaluate the work (for example `No space left on device` from every test, or a gate binary that could not start) — no verdict on the work exists
- WHEN the task is next ready for dispatch
- THEN pre-dispatch reuse does not treat the archive as judged: it re-validates it (scope + gate) like any same-run native-failure archive, and only a gate that runs and fails on the work burns the task's consideration.

### Requirement: Write-time scope guard for builtin workers

For attempts driven by the builtin harness (`cli: "builtin"`), a `write` or
`edit` tool call whose target path — resolved against the WORKTREE so
`..`/absolute/drive-relative escapes are rejected by the existing containment
guard first — is not covered by any entry in the task's `scope` SHALL be
rejected at tool-call time, and the rejection SHALL be returned to the model
as the tool result naming the path and the allowed scope, so the model can
correct course instead of burning the attempt. An empty `scope` means "any
file" and SHALL allow every path, exactly as at the end-of-attempt check.
This fail-fast check is a guard, not a substitute: the end-of-attempt scope
check and its archive-preserving failure SHALL remain for writes performed
through the `bash` tool and for CLI workers. Scope coverage SHALL be decided
by the same matcher as enforcement (`scheduler::scope_overlap` via
`execute::scope_violations`), so tool-time admission and attempt-end
enforcement always agree.

#### Scenario: out-of-scope write rejected at call time

GIVEN a builtin attempt with scope `["src/**"]`
WHEN it calls `write` on `README.md`
THEN the tool result is an error naming the path and allowed scope, and the
attempt continues.

#### Scenario: in-scope write allowed

GIVEN a builtin attempt with scope `["src/**"]`
WHEN it calls `write` on `src/lib.rs`
THEN the write succeeds.

### Requirement: Readonly attempt completion

`af` SHALL treat a task with `readonly: true` specially at attempt time: the
builtin harness rejects `write`/`edit` tool calls regardless of scope, and
when the agent stops normally the attempt SHALL be reported done WITHOUT
running an acceptance gate and WITHOUT merging — a readonly task produces no
committed task work by construction. A readonly attempt that leaves committed
or uncommitted work SHALL still preserve it via the standard archive path, and
cleanup SHALL remove the worktree. CLI-worker readonly attempts SHALL behave
the same: a normal stop = done, no gate, no merge.

#### Scenario: readonly attempt completes without gate or merge

GIVEN a `readonly: true` task
WHEN its agent stops normally
THEN the attempt is reported done, no acceptance gate runs, and no branch is
merged to the base.

#### Scenario: readonly write rejected by the harness

GIVEN a readonly builtin attempt
WHEN it calls `write`
THEN the tool result is an error stating the task is read-only.

### Requirement: Gate and agent-tool shell selection

Acceptance gates and the builtin harness's `bash` tool SHALL run via
`/bin/sh -c` on unix. On Windows, `af` SHALL prefer a POSIX `sh` on PATH
(git-bash) — probed once per process and cached — and SHALL fall back to
`cmd /C` only when no `sh` is reachable, so that POSIX-authored gates and
agent commands keep working on Windows hosts that ship git-bash. The
selection SHALL be a single shared decision: the agent's `bash` tool and
the acceptance gate runner MUST use the same shell function, so a dialect
that works for one works for the other.

#### Scenario: bash-idiom gate passes on Windows with git-bash

GIVEN a Windows host with git-bash `sh` on PATH
WHEN a gate uses POSIX idioms (`[ ]`, backticks, single-quoted pipes,
`./prog`)
THEN the gate passes under `sh` (where it previously failed as
"'.' is not recognized").

#### Scenario: no POSIX sh falls back to cmd

GIVEN a Windows host without `sh` on PATH
WHEN a gate runs
THEN the gate runs via `cmd /C`.

### Requirement: Turn-cap escalation on retry

For attempts driven by the builtin harness, before the harness loop starts the
orchestrator SHALL inspect stored receipts of the same task: if any earlier
failed attempt's error matches `harness: turn cap N reached`, the attempt SHALL
run with an effective turn cap of `2 × N_max` where `N_max` is the highest such
`N`, clamped to at most **128**, regardless of the configured base cap. If no
prior turn-cap failure exists, the effective cap SHALL resolve exactly as
before (task override → worker field → `TF_AGENT_MAX_TURNS` → 32).

#### Scenario: Retry after turn-cap death doubles the budget

- **WHEN** attempt 1 of task `A` fails with `harness: turn cap 12 reached`
  and attempt 2 is dispatched via the builtin harness
- **THEN** attempt 2 runs with a turn cap of 24

#### Scenario: Escalation is bounded

- **WHEN** a task's receipts record turn-cap failures at 64 and 128
- **THEN** the next attempt runs with a turn cap of 128 (ceiling), not 256

#### Scenario: Non-cap retries keep the configured cap

- **WHEN** attempt 1 of task `A` fails with a provider timeout and attempt 2
  is dispatched
- **THEN** attempt 2 runs with the cap the configuration resolves to
  (no escalation)

#### Scenario: Escalation survives resume

- **WHEN** a run is killed after attempt 1 died at the turn cap, and a fresh
  `af run` against the same state dir dispatches attempt 2
- **THEN** the receipts persisted by attempt 1 still trigger the doubled cap

### Requirement: Dispatch rounds read the current task config

Each dispatch round of `af run` SHALL be planned against the current
tasks/workers files (mtime-gated hot reload), and a reload failure SHALL
degrade to the last good config with a single warning, never to a campaign
abort. When the operator left the parallel ceiling to the default
(`AF_MAX_PARALLEL` unset or `0`), the pool capacity for a round SHALL be
recomputed from the reloaded config's enabled-worker count, so adding or
disabling workers while the campaign runs grows or shrinks the pool on the
fly; an explicit `AF_MAX_PARALLEL` SHALL remain a fixed ceiling across
reloads. In-flight attempts finish on the worker they started and are
unaffected by either change.

#### Scenario: hot reload refreshes ExecCtx for dispatch

- Given a campaign mid-run
- When the workers file changes (e.g. a worker is disabled) between rounds
- Then subsequent dispatch picks reflect the change without a restart

#### Scenario: adding a worker mid-run grows the pool

- Given a campaign launched with the default ceiling (AF_MAX_PARALLEL unset) and two enabled workers
- When a third worker is appended to workers.json while `af run` is running
- Then the next dispatch round runs with a pool capacity of three, so three disjoint-scope tasks may run concurrently

#### Scenario: disabling a worker mid-run shrinks the pool

- Given a campaign launched with the default ceiling and three enabled workers
- When one worker is set `enabled: false` while `af run` is running
- Then the next dispatch round runs with a pool capacity of two and no new attempt is routed to the disabled worker

#### Scenario: an explicit ceiling stays fixed

- Given a campaign launched with `AF_MAX_PARALLEL=4` and two enabled workers
- When a third worker is appended to workers.json while `af run` is running
- Then the pool capacity remains four (the operator's explicit ceiling is never recomputed)

(Shared scenarios for failure handling live in the config delta.)

### Requirement: Cooperative stop drains in-flight attempts

`af run` SHALL write a pid file (`af.pid`) into the state dir and SHALL check
a stop flag file (`stop`) each poll round; when the flag is present the loop
SHALL stop dispatching new attempts, let in-flight attempts finish through
their normal reap path, and exit non-zero with the board. The `af stop`
subcommand SHALL signal the pid recorded in the pid file (best effort) and
create the flag file. A hard kill of the orchestrator SHALL remain safe via
the existing startup heal.

#### Scenario: stop flag halts new dispatches and drains

- Given a running campaign with one in-flight attempt
- When the stop flag file appears in the state dir
- Then no new task is dispatched
- And the loop exits only after the in-flight attempt reaps, printing the
  board with a stopped marker and exiting non-zero

#### Scenario: af stop signals the pid file owner

- Given `af.pid` in the state dir naming a live af process
- When the operator runs `af stop`
- Then the orchestrator process is terminated and the flag file is created

#### Scenario: crash log captures an unexpected panic

- Given a running campaign
- When the run loop panics
- Then the panic message and location are appended to `<state dir>/crash.log`
- And the default panic output is preserved

### Requirement: Gate-failure defect detection

When a task's most recent AGENT-driven attempt (one that ran the agent, not a gate-only rerun) dies at the acceptance gate, `af run` SHALL compare its gate-error fingerprint to the fingerprint of the previous AGENT-driven gate-failed attempt of the same task. The fingerprint is the pair (exit code, whitespace-normalized tail) of the gate output as recorded on the receipt. When the two fingerprints are IDENTICAL and the task has at least two attempts recorded, `af` SHALL mark the task `failed` immediately — even while attempts remain under the retry budget — with the reason `repeated identical gate failure (<tail>) — task design defect`, persist it, print the early stop, and SHALL NOT dispatch further attempts for that task. A differing fingerprint (a flake, or an agent whose new work moved the gate's failure) SHALL fall through to the normal retry decision unchanged. Gate-only reruns (re-runs of the same committed work) SHALL NOT be used as comparison targets, so an identical result from re-running a single branch never triggers the stop by itself. The persisted receipts are the only evidence used, so the detection survives crash and resume.

#### Scenario: identical gate failure stops before the retry budget

GIVEN a task whose attempt 1 (a full agent run) dies at the gate with `PARSE-FAIL nix/…`, whose attempt 3 (another full agent run, after the cheap gate rerun of attempt 2) dies with the same `PARSE-FAIL` tail and exit code
WHEN attempt 3 is reaped
THEN the task is marked `failed` with reason `repeated identical gate failure (…) — task design defect`, even though `max_attempts` has not been reached, and no attempt 4 is dispatched.

#### Scenario: a different fingerprint retries normally

GIVEN a task whose attempt 1 dies at the gate with reason A and attempt 2 (fresh agent) dies with reason B (the agent changed the files the gate checks)
WHEN attempt 2 is reaped
THEN the task stays in retry flow and attempt 3 may still be dispatched.

#### Scenario: a gate-only rerun never triggers alone

GIVEN a task whose attempt 1 failed at the gate and attempt 2 was only a cheap gate rerun of the same committed work (no agent), failing identically by construction
WHEN attempt 2 is reaped
THEN no early stop fires (the comparison target must be a full agent-driven attempt with new work).

#### Scenario: detection survives resume

GIVEN a task whose two agent-driven attempts both died at the gate with identical fingerprints, split across two `af run` invocations
WHEN the second run reaps the later attempt
THEN the receipts persisted by the first run still trigger the early stop.

### Requirement: Retry prompts reuse the gate-failure receipt

The "Previous attempts" block in a retry prompt SHALL quote the receipt's `error` verbatim. Because gate-failure receipts now carry the Failing tail of the gate output (see the state delta), a task retried after a gate failure SHALL present that tail — the last lines the gate printed — to the next agent, so the agent is told why the gate rejected its work rather than shown a banner or an empty line. This is the ADR-13 mechanism unchanged; it only consumes the improved receipt content.

#### Scenario: retry prompt shows the gate's failing line

GIVEN a task whose only failed attempt died at the gate with a trailing `YAML-FAIL k8s/openedusuite/deploy-drawio.yaml` line
WHEN attempt 2 renders its "Previous attempts" block
THEN the block contains that trailing line, exactly as recorded on the receipt.

#### Scenario: first attempt and non-gate failures are unchanged

GIVEN a task whose attempt 1 failed on a provider timeout (no gate)
WHEN attempt 2 renders
THEN the block quotes the timeout's first line as before, and a first attempt renders no block at all.

### Requirement: Worker memory access (pi-memory)

A builtin worker (`cli: "builtin"`) whose `mcp` field is `true` SHALL have the native memory tools `memory_search`, `memory_store`, and `memory_stats` available alongside bash/write/edit. The tools SHALL operate directly on the pi-memory JSON store: `PI_MEMORY_STORE_DIR` when set, else `<HOME>/.pi/agent/memory/experiences.json`. `memory_store` SHALL append a schema-compatible entry — `mem_<base36>_<base36-millis>` id, ISO-8601 timestamp, `project` (defaulting to the campaign repo's basename), `topic`, `content`, `category` ∈ insight/pattern/decision/warning/todo/session, `tags`, `importance` 1–5 — via an atomic temp-file + rename write that never rewrites or deletes existing entries. `memory_search` SHALL return the top-N entries matching a query (keyword hits on topic, tags and content, boosted by importance), excluding superseded (`superseded_by` set) and expired (`valid_until` in the past) entries, with optional category filter and limit. `memory_stats` SHALL return entry counts by category. The memory tools SHALL be exempt from task scope guards (they never touch worktree files). A corrupt or missing store file SHALL degrade to an empty store rather than fail the attempt. Workers without `mcp: true` SHALL NOT have the memory tools registered.

#### Scenario: memory tools registered only when enabled

GIVEN a builtin worker with `mcp: true` and one without `mcp`
WHEN their tool lists are built
THEN only the mcp-enabled worker's list contains `memory_search`, `memory_store` and `memory_stats`.

#### Scenario: store round-trip is schema-compatible

GIVEN an empty store directory
WHEN `memory_store` writes an entry and `memory_search` queries for its topic
THEN the entry is returned with the stored topic, content, category, tags and importance, and the store file is valid JSON with an `entries` array.

#### Scenario: superseded entries are not searched

GIVEN a store containing an entry with `superseded_by` set
WHEN `memory_search` runs a query matching both it and a live entry
THEN only the live entry is returned.

#### Scenario: corrupt store does not fail the attempt

GIVEN a store file containing invalid JSON
WHEN the worker calls `memory_search` or `memory_stats`
THEN the tools return empty results and the attempt continues.

### Requirement: MCP tool access for builtin workers

A builtin worker whose `mcp` field is `true` SHALL have tools from configured stdio MCP servers available as `mcp__<server>__<tool>` functions. Server configuration SHALL be discovered from the first existing file of: the path in `AF_MCP_JSON` (when set), `<HOME>/.pi/agent/mcp.json`, `<repo>/.pi/mcp.json`. The file format SHALL be the pi-compatible `{"mcpServers": {name: entry}}` map honouring `command`, `args`, `env` (with `${VAR}` expansion from the orchestrator environment), `cwd`, `timeout` (seconds) and `enabled` (default true); entries with `url` (remote servers) or `enabled: false` SHALL be skipped, the former with a warning. The client SHALL speak JSON-RPC 2.0 over the child's stdio (newline-delimited): initialize handshake, `tools/list` for the tool surface, `tools/call` per invocation, with a per-request timeout defaulting to 60 seconds. A server that fails to spawn, handshake, or answer within its timeout SHALL have its tools reported as errors — the attempt SHALL continue, never crash. MCP children SHALL be spawned per attempt and killed when the attempt ends. Workers without `mcp: true` SHALL NOT spawn MCP clients.

#### Scenario: config discovery order

GIVEN `AF_MCP_JSON` naming an existing file
WHEN MCP servers are discovered
THEN only that file's entries are used; GIVEN it is unset, THEN `<HOME>/.pi/agent/mcp.json` wins over `<repo>/.pi/mcp.json`.

#### Scenario: remote and disabled entries are skipped

GIVEN an `mcp.json` with one `url` entry, one `enabled: false` entry, one stdio entry
WHEN servers are discovered
THEN only the stdio entry is connected and the url entry is warned about on the task log.

#### Scenario: tool call round-trip

GIVEN a discovered stdio server exposing an `echo` tool
WHEN the worker calls `mcp__<server>__echo` with `{"message": "hi"}`
THEN the tool result carries the server's response content.

#### Scenario: dead server degrades gracefully

GIVEN a configured server whose command exits immediately
WHEN the worker calls one of its tools
THEN the tool returns an error result naming the server, and the attempt continues.

### Requirement: Dispatch waits for a clean merge target

`af` SHALL NOT dispatch an attempt for a task whose merge target (the repository's current checkout) is dirty, because a gate-passing attempt could not be merged into it and a 30-minute agent run would be lost. A dirty target parks the dispatch: the task stays pending, NO receipt is written, NO attempt of `max_attempts` is consumed, and the loop re-checks the target on every cycle so dispatch resumes by itself the moment the operator commits or stashes. The loop SHALL log the reason (naming the first dirty path) once per distinct dirty set rather than on every cycle. An UNREADABLE target status (the path is not a git repository or does not exist) SHALL NOT park — that is the attempt's own error to report through the normal worktree failure path; parking on it would leave a task that can never dispatch. This check is the pre-flight; the merge-time guard in `worktree` remains as the backstop for a target dirtied mid-attempt.

When the task's repository has a pinned base branch (`repos.json` object entry), the pre-flight SHALL ALSO park the dispatch while the checkout's current branch is not that branch, with the same no-receipt / no-attempt semantics: a worktree cut from another branch would build on the wrong base and its merge could only target the wrong branch. The parked status SHALL name both branches (`waiting: merge target on branch '<current>' (campaign base is '<pinned>')`).

#### Scenario: dirty checkout parks dispatch without spending an attempt

GIVEN a pending task with `max_attempts: 3`
AND the repository checkout has an uncommitted edit
WHEN `af run` performs a dispatch cycle
THEN no agent is spawned, the task's attempt count is unchanged, no receipt is written, and the log names the dirty path.

#### Scenario: dispatch resumes when the checkout is clean

GIVEN a task parked by a dirty checkout
WHEN the operator commits the edit
THEN the next dispatch cycle runs the attempt normally.

#### Scenario: a clean checkout dispatches immediately

GIVEN a pending task and a clean checkout
WHEN `af run` performs a dispatch cycle
THEN the attempt is dispatched with no parking and no extra log output.

#### Scenario: an unreadable target is the attempt's error, not a park

GIVEN a pending task whose repository path exists but is not a git repository
WHEN `af run` performs a dispatch cycle
THEN the attempt is dispatched (not parked) and fails cleanly through the worktree error path, so the task reaches `failed` instead of spinning forever.

#### Scenario: a checkout on another branch parks a pinned task

GIVEN a task on a repository pinned to `main` with `max_attempts: 3`
AND the checkout is on `feature/x`
WHEN `af run` performs a dispatch cycle
THEN no agent is spawned, the attempt count is unchanged, no receipt is written, and the status names both `feature/x` and `main`.

#### Scenario: an unpinned repository dispatches on whatever branch is checked out

GIVEN a task on a repository registered as a plain path
AND the checkout is on `feature/x`
WHEN `af run` performs a dispatch cycle
THEN the attempt is dispatched and its worktree is cut from `feature/x` (recorded as the attempt's base branch).

### Requirement: Turn-cap continuation attempt

When the builtin harness stops an attempt because the turn cap was
reached (not by timeout, not by a failed gate) and the attempt's last
verifiable state was healthy — the task's fast checks (e.g. `cargo
check` or the task's declared quick gate prefix) pass and at least one
commit exists on the attempt branch — af MAY dispatch one continuation
attempt for that task. The continuation is an agent run whose prompt carries the previous
attempt's transcript tail (last ≤ 50 turns, rendered as
`previous-attempt-context`) plus the standard prompt, is subject to the
normal acceptance gate, and consumes one retry attempt from the task's
budget. Its worktree SHALL be seeded from the capped attempt's kept work
whenever there is any: when the task's newest archived attempt branch
(`<branch_prefix>/<id>-rejected-<ts>`) carries committed work that the
task's CURRENT scope covers — the same scope re-validation pre-dispatch
reuse applies, and never the gate — the continuation branch SHALL start
at that archive's tip, so the committed work is present in the worktree,
the branch continues it, and the prompt names the archive it was seeded
from; only when no in-scope kept work exists is the worktree fresh. A task SHALL have at most one
continuation per exhausted cap; if the continuation also hits the cap,
the attempt fails as today. Opt-out per worker via `continuation: false`.

#### Scenario: capped attempt with healthy tree gets one continuation

- GIVEN a worker with `continuation` unset and an attempt that reached the turn cap with committed, compiling work
- WHEN the attempt is judged
- THEN exactly one continuation attempt is dispatched with the transcript tail in its prompt, in a worktree seeded from the capped attempt's archived in-scope work (the commits are present and the prompt names the archive), instead of a plain retry.

#### Scenario: continuation is gated and budgeted

- WHEN the continuation attempt finishes
- THEN its work must pass the acceptance gate to merge, and the task's attempt counter includes it.

#### Scenario: capped attempt with broken tree fails as today

- GIVEN an attempt that reached the turn cap with failing checks or no commit
- WHEN the attempt is judged
- THEN no continuation is dispatched and the normal retry path applies.

#### Scenario: continuation opt-out

- GIVEN a worker configured with `"continuation": false`
- WHEN its attempt hits the turn cap
- THEN no continuation attempt is dispatched.

#### Scenario: continuation without kept work starts fresh

- GIVEN a worker with `continuation` unset and an attempt that reached the turn cap whose archived work is out of the task's CURRENT scope, or that left no archive
- WHEN the continuation is dispatched
- THEN its worktree is fresh (no seeded commits), the transcript tail is still in the prompt, the archived branch (if any) is left untouched and named in the prompt.

### Requirement: A task already landed on the base is done without an agent

Before dispatching an attempt for a `ready` task, `af` SHALL check whether the task's work is already on the base branch: an attempt branch `<prefix>/<id>` exists and its tip is an ancestor of the base branch, or the base branch history contains the task's own merge commit (`af: <id> — …`). In either case `af` SHALL mark the task `done` without an agent, gate, receipt or spent attempt, remove the stale attempt branch and worktree, and log `✓ <id> already on <base> — done (agent not re-run)`. A branch with commits that are not on the base is not "landed" and dispatches normally.

#### Scenario: crash between merge and done is healed without an agent

GIVEN a task whose merge commit is on the base but whose run-state says `ready` (the `done` was never persisted)
WHEN `af run` reaches the task
THEN it is marked `done`, no agent runs, no receipt is written, and the log names the base branch.

#### Scenario: a landed branch is not re-dispatched

GIVEN an attempt branch whose tip is an ancestor of the base
WHEN `af run` reaches the task
THEN the task is marked `done` and the branch and worktree are removed.

#### Scenario: a branch with unlanded commits still dispatches

GIVEN an attempt branch with one commit that is not an ancestor of the base
WHEN `af run` reaches the task
THEN the attempt is dispatched normally.

### Requirement: A declined reuse names the gate's evidence

When pre-dispatch reuse declines an archived branch because the acceptance gate fails, `af run` SHALL record the gate's evidence — the exit status and the same bounded tail of gate output that a failed attempt stores in `last_error` — in the run-log line that declines the branch (at most once per candidate archive) and in the task's `last_error`, prefixed `reuse rejected <branch>:`. The prefix SHALL be distinguishable from an attempt's own gate-failure line and SHALL NOT contain the phrase that triggers the fresh-attempt fallback. A decline for scope SHALL keep naming the offending paths. The archived branch SHALL be left in place, and no attempt SHALL be spent by the decline.

#### Scenario: a gate decline prints the failing test

GIVEN a ready task with an archived branch whose acceptance gate fails on a named test
WHEN pre-dispatch reuse declines it
THEN the run-log line names the branch, the gate's exit status and the failing test, and the task's `last_error` starts with `reuse rejected <branch>:`.

#### Scenario: the dispatched agent sees why the archive was declined

GIVEN a reuse decline recorded in the task's `last_error`
WHEN the task is dispatched to an agent
THEN the prompt's previous-error section carries the decline line.

#### Scenario: a scope decline still names the paths

GIVEN an archived branch that changes a path outside the task's current scope
WHEN pre-dispatch reuse declines it
THEN the run-log line names that path and no attempt is spent.

### Requirement: Kept work is named in the retry prompt

Every agent-driven retry whose task has an archived attempt branch SHALL
render that branch into the prompt's previous-error context, with an
explicit restore instruction — the branch name exactly as the receipt
names it (`work kept on branch <branch>`), and `git cherry-pick
<oldest>^..<tip>` or `git checkout <branch> -- .` as the way to bring the
work back — in addition to the error text itself. The section SHALL tell
the truth about the worktree: for an attempt that was seeded from kept work
it SHALL say the work is already present and name the branch (no restore
instruction); for every other attempt it SHALL say the worktree starts
without it. The instruction is advice, never a shortcut: the gate still
judges whatever the agent does.

#### Scenario: retry prompt names the kept branch

GIVEN a task whose previous attempt failed at the acceptance gate with committed work kept on `tf/<id>-rejected-<attempt>-<ts>`
WHEN the next attempt's prompt is rendered
THEN its previous-error section carries the gate's error text AND names `tf/<id>-rejected-<attempt>-<ts>` with a restore instruction, while a first attempt's prompt names no branch.

#### Scenario: a seeded attempt says the work is present

GIVEN a continuation seeded from an archived branch
WHEN its prompt is rendered
THEN the section says the kept work is already in the worktree and names the branch, with no restore instruction.

### Requirement: Interrupted work is kept and resumed

When startup heal finds a stale `running` attempt that must re-run the agent
and the attempt branch still carries committed work, `af` SHALL preserve
that work on an archived branch (`<branch_prefix>/<id>-rejected-<attempt>-<ts>`,
the archive a failed attempt gets) before the stale worktree and attempt
branch are cleared, and the `interrupted` receipt SHALL name that branch
(`; work kept on branch <name>`) — an orchestrator exit never deletes paid
work. The attempt that replaces it follows the continuation's seeding rule:
its worktree starts at that archive's tip when the task's CURRENT scope
covers it, otherwise it starts fresh with the branch named in its prompt.
The interrupted attempt SHALL NOT consume the task's retry budget for the
first TWO interruptions of a task; a third and further interruptions count
as before, so a crash loop (OOM kill, reboot) still reaches `max_attempts`.
None of this makes an `interrupted` receipt a worker verdict.

#### Scenario: interrupted committed work survives the orchestrator

- GIVEN an attempt killed with its orchestrator mid-run whose branch holds two commits
- WHEN the next `af run` heals the task
- THEN the work exists on an archived `…-rejected-…` branch, the `interrupted` receipt names it, and the next attempt's worktree starts at its tip.

#### Scenario: interrupted budget is bounded, not free

- GIVEN a task interrupted three times by orchestrator exits and `max_attempts = 3`
- WHEN the budget is evaluated after each interruption
- THEN the first two interruptions leave the budget unchanged and the third consumes it: the task can start at most five attempts in total, and then fails with the interrupted error.

### Requirement: A gate verdict is remembered per commit for the run

Within one `af run`, the acceptance gate SHALL run at most once per task
per commit. A verdict (exit status and output tail) for a commit SHALL be
recorded when it is produced — by an attempt's post-agent gate or by a
pre-dispatch re-validation — and any later gate that would run on the
SAME task and the SAME commit during the same run SHALL reuse that
verdict instead of running again: a remembered failure fails the attempt
or declines the reuse with the remembered exit status and tail (receipts
name the same commit and carry the same `error`), a remembered pass is
only ever followed by the merge it already implies. The record SHALL live
in memory for the run only — dropped when the process exits, since a gate
host that was out of disk may be fixed between runs — and SHALL never
apply across tasks or to a different commit.

#### Scenario: a commit is gated once per run

GIVEN a pre-dispatch re-validation whose gate fails on commit S of an archived branch, and a following agent dispatch that attaches to the same commit S as a gate-only retry
WHEN the gate-only retry starts
THEN the gate is not run again: the retry fails immediately with the remembered exit status and tail, and both receipts name commit S.

#### Scenario: a different commit is gated anew

GIVEN a remembered failing verdict for commit S of a task
WHEN an attempt brings a commit T ≠ S of that task to the gate
THEN the gate runs on T.

#### Scenario: verdicts do not outlive the run

GIVEN a remembered failing verdict for commit S
WHEN a new `af run` gates commit S
THEN the gate runs.

### Requirement: Agent homes are per-attempt scratch

The builtin harness's tool calls (and any CLI agent af spawns) SHALL run with
`HOME` pointing at a per-attempt scratch directory under the state dir
(`<state>/homes/<task>-<attempt>/`), not the orchestrator's real home. The
scratch home SHALL be created for the attempt and removed with the attempt's
cleanup. The orchestrator's home SHALL NOT be reachable through the agent's
environment: an agent that reads `$HOME` finds its own scratch directory, and
the SSH keys, cloud credentials, shell history and other campaigns' state that
live in the real home are outside its view.

This is the local equivalent of the discipline a remote-agent wrapper
applies with `env -i` plus a clean per-host `HOME`: a session must not inherit
the host's stored keys or plugins. The env allowlist withholds VARIABLES;
the scratch home withholds the FILESYSTEM the agent could otherwise read
through the home directory. Both layers are required — neither alone is
containment.

`AF_AGENT_HOME=orchestrator` SHALL opt out (the agent sees the real home),
for the rare worker that genuinely needs the operator's credentials (a CLI
that reads `~/.config/<tool>/`). The opt-out SHALL be logged on every attempt
that uses it, so a campaign that silently depends on it is visible in the log.

#### Scenario: the agent's home is its own scratch directory

GIVEN a builtin agent whose first bash tool call is `echo $HOME`
WHEN the attempt runs
THEN the output is the per-attempt scratch directory under the state dir, and it is not the orchestrator's home.

#### Scenario: the real home is not reachable through the environment

GIVEN the orchestrator runs with `HOME=/home/op` containing `~/.ssh/id_rsa`
WHEN an agent's bash tool calls `ls $HOME/.ssh`
THEN it finds nothing (the scratch home has no `.ssh`), and the attempt's receipt is unaffected.

#### Scenario: the opt-out is explicit and logged

GIVEN `AF_AGENT_HOME=orchestrator`
WHEN an attempt runs
THEN the agent sees the orchestrator's real home, and the attempt log records that the opt-out was used.

### Requirement: Remote agent trust boundary is documented and pinnable

A `host` worker (`af remote-work`) and any wrapper that runs the agent on
another machine (a remote-agent fleet wrapper) execute the agent OUTSIDE the
orchestrator's process sandbox: the env allowlist applies to the ssh CLIENT,
not to the remote session. The remote session's containment is the wrapper's
responsibility — `env -i` plus a clean per-host `HOME`/`TMPDIR` is the
established pattern — and `af` SHALL document this boundary where the worker
schema and the sandbox chapter describe remote execution, so an operator does
not assume the allowlist crosses ssh.

Fleet ssh invocations SHALL support pinning host keys: a wrapper that uses
`StrictHostKeyChecking=accept-new` (trust-on-first-use) SHALL offer a
`known_hosts` fragment option, and `af`'s documentation SHALL recommend
pinning for any fleet whose hosts are not re-imaged frequently. TOFU is
acceptable for a known, stable fleet; it is not acceptable where a host name
can be re-resolved to a different machine.

#### Scenario: the boundary is stated where remote workers are documented

WHEN an operator reads the worker schema or the sandbox chapter
THEN the document states that the env allowlist does not cross ssh and that
the remote session's containment is the wrapper's responsibility.

#### Scenario: host keys can be pinned

GIVEN a fleet wrapper configured with a known_hosts fragment
WHEN it connects to a fleet host
THEN ssh verifies the host key against the fragment instead of accepting any key on first use.

### Requirement: Two consecutive turn-cap deaths emit a split hint

The status board SHALL tag a task whose last two attempts both failed by
reaching the turn cap with a split hint, and the postmortem SHALL repeat
that hint.

#### Scenario: hint at two consecutive turn-caps

- **WHEN** a task's last two attempts both failed with `turn cap reached`
- **THEN** the status board shows the `[split?]` tag for that task

#### Scenario: no hint at one turn-cap or other failures

- **WHEN** a task has one turn-cap failure, or two failures of other classes
- **THEN** the board shows no split hint

#### Scenario: postmortem repeats the hint

- **WHEN** the postmortem lists a task with two consecutive turn-cap deaths
- **THEN** it emits a "split this task" suggestion naming the task id
