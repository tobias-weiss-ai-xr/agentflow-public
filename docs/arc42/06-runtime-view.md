# 6. Runtime View

## 6.1 Main scenario: `af run`

```mermaid
sequenceDiagram
  participant U as User
  participant M as main
  participant S as Scheduler
  participant R as Router
  participant E as Execute
  participant WT as Worktree
  participant A as Agent CLI
  participant G as Gate
  participant ST as State

  U->>M: af run
  M->>S: load config (tasks.json, workers.json, repos.json)
  S->>ST: read persisted state, resume
  S->>S: heal stale worktrees (archive + remove)
  loop poll every AF_POLL s (wake-on-completion)
    S->>S: reap finished attempts (status, receipts)
    S->>S: check budget cap (AF_MAX_WALL_CLOCK_S)
    S->>S: build ready queue (deps met, ≤ max parallel, no contention)
    S->>S: deadlock check → exit 2 if blocked
    S->>S: dirty-target pre-flight (park dispatch if merge checkout is dirty)
    S->>R: pick free worker by UCB1 (trust + exploration + cost/duration tie-break)
    alt ready task & free worker
      S->>E: dispatch task on worker
      E->>WT: worktree add (fresh branch per attempt)
      E->>E: render prompt from template (scope/acceptance/task context + retry-block substitution)
      E->>A: spawn agent CLI (scoped env, sandbox, timeout, stall watchdog)
      A-->>E: exit code, JSON transcript / text log
      E->>E: if dirty worktree, commit it before judging
      E->>E: scope check (changed_paths vs task.scope)
      E->>G: run acceptance gate (scoped env, timeout, replay contract)
      G-->>E: pass/fail + output
      alt gate passed & scope ok & merge ok
        E->>WT: git merge to base branch (serialized per repo)
        E->>WT: verify branch tip is ancestor of HEAD
        E->>ST: status done + receipt (outcome: merged, provenance + gate proof)
      else any failure
        E->>WT: archive branch as <branch>-rejected-[<attempt>-]<ts>
        E->>ST: status failed, attempt++, receipt (outcome: failed/interrupted)
      end
    end
  end
  end
  opt campaign declares a goal (director decision points: 6.7)
    S->>G: run goal.done gate from repo root on the base branch
    G-->>S: exit 0 → exit 0; non-zero → director consult → exit 4 when no work is created
  end
  M-->>U: final status board (exit 0 = all done + goal met, 2 = deadlock, 3 = budget, 4 = goal unmet)
```

![Runtime view — af run](assets/06-runtime.png)

**What a receipt records at merge time (receipt provenance).** Every
receipt af writes carries `receipt_version` `1` and attribution:
`af_version` (exactly what `af --version` prints), `base_commit` (the merge
base of the attempt branch and the merge target, taken BEFORE the merge —
so a receipt names the base even when the attempt fails at the gate) and,
on `merged` and `recovered` receipts, the `commit` `worktree::merge`
created (the merge reads its own commit id while the merge lock is still
held). Whenever an acceptance gate
ran for the attempt, the receipt also carries its proof: `gate` with
`exit_code` (`null` when the timeout killed the gate), and the lowercase-hex
SHA-256 plus byte length of the gate's combined stdout and stderr — the same
byte stream whose tail a failed receipt's `error` carries, so a merged
receipt can show which gate output approved it without storing it verbatim.
Every provenance field is optional with a serde default: receipts written
before the change load unchanged and read as `receipt_version` `0`, and
provenance never alters ledger arithmetic (cost, trust, waste).

## 6.2 Auto-reuse (round 13)

Before dispatching an agent for a task, `af run` looks for an archived branch
of that task whose changed paths already satisfy the task's CURRENT `scope`.
When one qualifies, it re-runs the gate on that branch and merges it — printing
`↺ <id> reused archived branch <name>` — without invoking an agent at all. A
reuse is NOT an attempt (no receipt, no worker, no cost). `AF_NO_REUSE=1`
disables it. The gate stays the sole arbiter of what merges, so reuse can only
ever save money.

A task whose LAST attempt died at the gate has its archive treated as JUDGED:
re-validating it would loop the same rejected work and starve the
fresh-attempt fallback, so the task's same-run consideration is burned and the
next attempt is a fresh agent. The exception is a gate that could not EVALUATE
the work at all (a host fault, or the accept timeout killing it) — no verdict
exists, so its archive stays salvageable and the task earns a **budget
credit**: the attempt ceiling rises by one, at most twice per task. A credit
raises the ceiling; it never renumbers or refunds an attempt.

## 6.3 Kept work: continuing from the archive

A turn-cap continuation, and the attempt that replaces an interrupted one, do
not start from an empty tree. `execute::seed_from_archives` picks the task's
newest archived branch whose committed work the task's CURRENT `scope` covers
— the same predicate pre-dispatch reuse applies, decided WITHOUT the gate —
and the attempt branch is cut at that branch's tip. The paid commits are in
the worktree from the first second, the gate judges them like any other commit,
and the merge is unchanged.

The prompt says which of the three cases applies: the work is already present
(no restore instruction), an archive exists but was not seeded (branch name
plus the restore command), or nothing was kept (no section).

## 6.4 Crash / resume scenario

- `state/` is updated **before** each visible transition — an attempt that is
  spawned but not yet recorded cannot lose work; a merge is recorded only after
  git confirms it.
- If `af` is killed: the attempt is recorded as `interrupted` (outcome, not a
  verdict) with the worker and an upper-bound duration. On restart,
  `heal_stale_attempt` archives the stale worktree's branch (preserving the
  work — the receipt names it as `work kept on branch <name>`) and removes the
  worktree; the attempt that replaces it is seeded from that archive. The
  first two interruptions of a task earn a budget credit each, so an
  orchestrator that dies repeatedly does not spend the task's budget — while
  the third and later do, so a crash loop still reaches `max_attempts`. State JSON is written atomically (temp +
  fsync + rename), so a torn kill never leaves corrupt JSON — a torn write is
  reported by name, never silently empty.
- A lock file (`state/state.lock`, pid-recorded) prevents two `af` processes
  from sharing one state dir; a dead pid is accepted (stale lock does not block).

## 6.5 Retry scenario

- On gate failure, scheduler increments attempt counter; if `attempt < max_attempts`
  the task is re-queued. Each retry gets a **fresh branch + fresh worktree**
  (never reuses dirty state). Release of the worker slot and re-queue obey the
  same contention/priority rules as first dispatch.
- **Gate-failure defect detection**: when a task's most recent agent-driven
  attempt dies at the acceptance gate, `af run` compares its gate-error
  fingerprint (exit code + whitespace-normalized tail) to the previous
  agent-driven gate-failed attempt of the same task. Two identical
  fingerprints with `attempts ≥ 2` mark the task `failed` immediately with
  reason `repeated identical gate failure (<tail>) — task design defect`,
  stopping further retries. Gate-only reruns (wall-clock < 5 s, no agent
  turns) are skipped as comparison targets — only two INDEPENDENT agent runs
  producing byte-identical gate output trigger the stop.
- `retry_delay_s` (default 0, opt-in) paces retries of the SAME task: after a
  failed attempt that will be retried, the task waits this many seconds before
  its next attempt starts. The wait rides the retry path only — first attempts,
  first-try merges, and other workers' dispatches are never delayed.
- **Adaptive per-worker backoff**: a worker whose attempt fails as
  infrastructure (`failure_class: "infra"` — provider 4xx/5xx, rate limit,
  missing API key, transport abort, harness timeout) is cooled down before
  it can be picked again,
  escalating 30 s → 60 s → 120 s → 240 s → 300 s ceiling. Any verdict
  (merged, verified, or non-infra failed) resets the escalation to level 0.
  A solo worker (only one enabled) is capped at 30 s so the campaign keeps
  retrying rather than idling for minutes.
- Retry prompts (attempt ≥ 2) render the task's earlier failures so the agent
  avoids repeating them (ADR-13): the template's `{{PREVIOUS_ERROR}}` token
  carries the block (rendered empty on attempt 1); a template without the
  token gets the block appended. Per-task `context` (string or array) is
  injected via `{{CONTEXT}}`, and a `{{#CONTEXT}}…{{/CONTEXT}}` section drops
  when the task declares none. Gate-failure receipts carry the failing TAIL
  of the gate output (not the first banner line), so the retry prompt tells
  the next agent why the gate rejected the work.
- **Attempt facts + capability sections** (worker-context-memory-mcp): every
  prompt renders `{{ATTEMPT}}` / `{{MAX_ATTEMPTS}}` so a retry knows its
  budget position. `{{#CONFLICT}}…{{/CONFLICT}}` (rebase guidance) renders
  ONLY when the previous error text carries git's `CONFLICT` marker — a
  gate-failure retry or a first attempt never sees it.
  `{{#MEMORY}}…{{/MEMORY}}` (memory-tool guidance) renders ONLY for workers
  with `"mcp": true`.
- **Worker memory/MCP capability surface** (`"mcp": true`): a builtin worker
  then gets the native pi-memory tools (`memory_search`/`memory_store`/
  `memory_stats` — append-only writes into the shared
  `~/.pi/agent/memory/experiences.json` store, corrupt store ⇒ empty
  results, exempt from worktree scope guards) plus the MCP stdio clients
  from `AF_MCP_JSON` → `~/.pi/agent/mcp.json` → `<repo>/.pi/mcp.json`:
  each server is spawned at attempt start, handshaked, its tools exposed as
  `mcp__<server>__<tool>`, and the child killed when the attempt ends
  (dead server ⇒ error result, attempt continues; remote `url` entries are
  skipped). Absent/false `mcp` keeps the legacy surface byte-for-byte; for
  `cli: "pi"` with `"mcp": false`, af appends pi's documented `--no-mcp`
  kill switch (other CLIs untouched).

**Blocked merges do not retry the agent.** A gate-passing attempt whose merge
is refused for a non-content reason (dirty target, checkout on another
branch, untracked files git would overwrite, hook refusal) parks in phase
`merge_blocked`: no receipt, no attempt spent, git's message in
`last_error`. The dispatch loop retries the merge alone — no agent, no gate —
no earlier than `retry_delay_s`; a restart resumes merge-only. Only a content
conflict is a verdict on the work (one rebase-and-regate retry, then failed).
The merge target itself is pinned per attempt (`repos.json` object entry,
else the branch observed at worktree creation); a checkout that moved off the
pin parks the dispatch and the merge until it is back. When the pre-dispatch
reuse gate declines an archived branch, the decline line carries the gate's
exit status and bounded tail (`rejected: gate failed (exit <code>): <tail>`)
and the task's `last_error` starts with `reuse rejected <branch>:`, so the
next agent sees why the kept work was not merged.

## 6.6 Recovery scenario (`af recover`)

- `af recover --task ID [--attempt N] [--dry-run]` selects the newest archived
  branch (`<branch>-rejected-[<attempt>-]<ts>`) for the task, re-checks scope,
  re-runs the gate, and merges on success — **without re-invoking the agent**.
- `--attempt N` restricts to archives whose parsed attempt == N; without the
  flag, newest-by-ts is selected. Legacy 3-field archives (no attempt) parse as
  attempt 0.
- Exit 0 = recovered; exit 2 = nothing to recover / unknown task / no archive
  for the requested attempt; exit 1 = still fails its re-check (branch kept).
- A `recovered` receipt (outcome `"recovered"`, `wall_clock_s: 0.0`) is
  appended; `af cost` pairs it with the original failed receipt and shows a
  `RECOVERED:` line, excluding the salvaged failed receipt from `WASTED`.
- The failed attempt's receipt is never rewritten — history is append-only.

## 6.7 Cost report (`af cost`)

- The per-worker trust table shows `WORKER`, `WINS/TOTAL`, `TRUST`, `MEAN_S`,
  and `COST`. When any worker in the selection has infra-class failures, an
  `INFRA` column is inserted after `MEAN_S` (showing the count or `-`), and a
  footnote names each affected worker with its count and most recent infra
  error. An all-healthy selection (no infra failures) omits the column and
  footnote entirely — byte-identical to the pre-change report.
- The `INFRA` column narrows with the same selection (`--last`, `--since`,
  `--task`) as the rest of the report, so a worker's drift over a specific
  window is visible next to its trust.

## 6.8 Director decision points (campaign with `goal.director`)

Only when the campaign declares a director; a campaign without `goal`
behaves exactly as in 6.1. The director is consulted at five decision
points and at no other time, so its cost is bounded by the number of
decision points, never by the number of attempts.

```mermaid
sequenceDiagram
  participant L as run loop
  participant C as director::Control
  participant P as prompt
  participant X as execute::consult_cli / harness::complete_once
  participant D as Director worker
  participant A as actions
  participant F as tasks.json
  participant J as director.jsonl

  L->>L: reap / hot-reload / deadlock check
  alt (a) deadlock · (b) task exhausted retries · (c) board green, done gate failed · (d) campaign spend crossed a budget quarter · (e) every check_every_rounds rounds
    L->>C: at_focusing(reason, explanation, focus = task ids)
    C->>C: may_consult? (rounds, new-task budget, director spend) → journal `skipped` and answer give_up otherwise
    C->>P: render request (goal, done-gate output, task facts + receipt history, budgets, prior actions, memory if mcp)
    P->>X: prompt file prompts/director-{round}.md, cwd = state dir
    X->>D: run director worker (no tools, bounded)
    D-->>C: JSON array of typed actions (or prose / error)
    C->>A: parse (tolerant) → validate (pure) → apply (atomic rewrite)
    A->>F: add/revise task (re-parse check, temp+rename) — hot-reload picks it up
    A->>L: retry_with_hint → run-state re-arm (Ready, hint budget ≤ 2 × max_attempts)
    C->>J: append record (round, reason, facts, raw response, verdicts, cost, duration)
    C->>L: receipt under __director__ + Consulted { creates_work, gave_up, … }
    alt creates_work
      L->>L: invalidate config mtime → re-evaluate (deadlock → continue; done gate re-runs once new work is done)
    else no work / give_up / out of rounds
      L->>L: deadlock → exit 2 · unmet goal → print done-gate tail, exit 4
    end
  end
```

The director worker never executes campaign tasks (`pick_worker` skips
it); `--no-director` short-circuits `Control::new` before the journal is
even read; `--dry-run` prints the decision points without a consultation.

## 6.9 Decision layer (campaign with a `decisions` block — ADR-18)

A campaign with `decisions` consults a decide worker — an ordinary
`command` worker (`scripts/decide-shim.py` → decide-server, one forward
pass over ≤ 5 options) — at exactly two kinds of moments:

```mermaid
sequenceDiagram
  participant L as run::reap
  participant R as deterministic rules
  participant D as decision::Decider
  participant X as decide worker (command)
  participant J as decisions.jsonl
  L->>R: Failed(err)
  R-->>L: repeated gate defect → Failed (no consult)
  R-->>L: attempt ceiling → Failed, point (b) (no consult)
  R-->>L: infra class → backoff (no consult)
  L->>D: triage (gate failure / non-infra, retries left)
  D->>X: fault question (5 options)
  X-->>D: distribution
  D->>X: next question (4 options, informed by fault)
  X-->>D: distribution → band
  alt apply band
    D-->>L: retry / escalate_cascade (cascade_top) / give_up (Failed, point b) / needs_revision (→ point f consult)
  else escalate band
    D-->>L: leaning queued for a point (f) consult (director only)
  else defer band or any error
    D-->>L: pre-existing policy, unchanged (fail open)
  end
  D->>J: one record per question (probabilities, band, action / why not applied)
```

In front of every ADR-17 director consult (after the skip conditions, so a
skipped consult costs no round) the decide worker is pre-screened with one
question; an apply-band `proceed`/`declare_done`/`give_up` removes the
consultation — the pre-screen can only ever remove, never add. A
`triage`-reason consult (point f) carries the model's leaning into the
existing director machinery. Every decide-worker invocation leaves a
zero-cost `__decide__` receipt so deciding time shows in `af cost`; the
decide worker is excluded from all task routing. Absent `decisions`: byte-
for-byte 6.1/6.7. `af decisions` reports the journal (§ 6.6 family).

## 6.10 Concurrency model

- One process; per-attempt threads via `std::thread::scope`; git/agent/gate run
  as subprocesses awaited with timeouts and kill-trees (no zombies).
- The **single writer** guarantees serialized state transitions; reads during
  dispatch are lock-free snapshots.
- Merges are serialized per repository (single `MergeLocks` map in-process).
- Contention: tasks whose `scope` globs overlap are not dispatched concurrently.
- The parallel ceiling is re-derived per dispatch round: with `AF_MAX_PARALLEL`
  left at the default (`0`), capacity = the current enabled-worker count of
  the reloaded `workers.json` (`pool_capacity`), so a hot reload that appends
  a worker grows the pool and one that disables a worker shrinks it — no
  restart needed. An explicit `AF_MAX_PARALLEL=N` stays a fixed ceiling.

## 6.11 Run-hygiene behaviors

These behaviors keep campaigns healthy across dead runs, leftover state,
dirty bases, turn-cap stops, merge conflicts, and branch/base residue. Each
is a delta over the lifecycle above; full detail in § 10 (Runtime View —
run-hygiene behaviors).

1. **Stale-run reconciliation** — `af run` startup and `af status` /
   `af api status --json` probe the pid file (`<state dir>/af.pid`). A dead
   orchestrator pid reconciles every task persisted as `running` before
   dispatch (re-dispatch via the stale-attempt heal when budget allows,
   else `failed` with `previous run interrupted (no pid <N>)`); `af status`
   prints `warning: orchestrator pid <N> is dead; <k> task(s) stuck in running`.
2. **`af clean --all`** — extends `af clean`: sweeps finished campaign state
   dirs (no live pid, all tasks terminal `done`/`failed`) into
   `<campaign home>/trash/`, salvages dirty worktree files to
   `trash/salvage/<dir>/<relpath>`, and removes stale
   `/tmp/<campaign>-launch.pid` files naming dead processes.
3. **Launch preflight** — `af run` refuses to start when a configured repo's
   merge target is dirty, a task references a repo missing from `repos.json`
   with no default to serve it, or `AF_STATE_DIR`/`AF_REPO_DIR` are relative;
   `--allow-dirty-base` downgrades the dirty-base check to a warning.
4. **Turn-cap continuation** — a turn-capped attempt (not timeout/gate) whose
   branch carries committed, healthy work gets at most one continuation: a
   fresh attempt in a fresh worktree whose prompt carries the prior
   transcript tail (`previous-attempt-context`, last ≤ 50 turns); it consumes
   a retry attempt and must still pass the acceptance gate; per-worker opt-out
   `"continuation": false`.
5. **Merge-conflict auto-retry** — a conflicting merge of a gate-passing
   attempt gets exactly one recovery before failure: abort the merge, rebase
   the attempt branch onto the current target head, re-run the acceptance
   gate in the rebased worktree; pass → retry the merge (receipt journals a
   `merge_retry` phase), fail → archive the branch as today, no leftover
   merge state in the target.
6. **Attempt instrumentation (af-selfimprove-r1)** — the dispatch loop's
   poll tick touches `heartbeat_unix` on the in-flight attempt (bounded
   INTERRUPTED durations in `af cost`); the router applies a one-turn
   cooldown to a worker whose last attempt failed `[infra]`; a task may
   override `agent_timeout_s` (env > task > defaults > 3600); the board
   tags `[split?]` on two consecutive turn-cap deaths.
7. **Branch teardown + base visibility (af-selfimprove-r2)** — the reap's
   `Outcome::Merged` arm deletes the attempt branch (`worktree::drop_branch`,
   best-effort `git branch -D`, never fails the run) BEFORE the state flips
   to Done: the merge commit is on the base branch and its id is in the
   receipt, so the branch carries nothing unique. `af clean --all` sits in
   `run::clean` and additionally sweeps FINISHED campaigns' merged-attempt
   and `-rejected-*` branches across every configured repo (keep = tasks
   Running in ANY nearby campaign state dir; `--dry-run` lists first; a
   plain `af clean` sweeps nothing of finished campaigns). The `af status`
   board gained a `BASE` column naming each task's base branch per repo
   (`-` when unset) and tags `[base not adv]` when the latest receipt's
   merge commit is not an ancestor of the base tip — the board's rendering
   of a **base not advanced** campaign (§15 ask (c)); the postmortem prints
   the same ancestry check as a per-repo `base <branch>: advanced/not
   advanced` line.
