# 8. Cross-cutting Concepts

## 8.1 Effect Sandwich (pi-durable)

Every attempt is modeled as an effect sandwich with durable checkpoints so a
crashed orchestrator resumes the attempt without re-running the expensive,
non-replayable agent step:

```
commit intent: AttemptPhase::Spawned        → resume = RerunAgent
    ↓
   AGENT (subprocess, non-replayable)
    ↓
commit outcome: AttemptPhase::AgentDone     → resume = RerunGate
    ↓
   GATE (idempotent)
    ↓
commit outcome: AttemptPhase::GatePassed    → resume = MergeOnly
    ↓
   MERGE (idempotent)
```

- **Spawned**: worktree created, agent about to spawn. Crash resume →
  `RerunAgent` (always safe: no durable agent outcome yet).
- **AgentDone**: agent exited 0, change committed on attempt branch. Crash
  resume → `RerunGate` (skip agent, the work is already durable).
- **GatePassed**: gate passed. Crash resume → `MergeOnly` (idempotent merge
  step only).

The phase is persisted in `TaskStatus.phase` BEFORE each boundary so a killed
orchestrator's stale `Running` state can be healed by finishing only the
uncommitted effects.

## 8.2 Trust Model (ADR-12, ADR-13)

### 8.2.1 Measured routing

Worker selection uses **UCB1** (Upper Confidence Bound 1):

```
score = mean_reward + exploration_term
  where mean_reward = (wins + 1) / (total + 2)   # Laplace-smoothed
        exploration_term = √(2 * ln(N_total + 1) / (n_worker + 1))
```

`N_total` = sum of all attempts recorded. The exploration term guarantees every
worker gets an attempt eventually; a strictly higher mean always displaces the
incumbent unconditionally (measured reliability outranks every assumed
heuristic).

The trust mean is **Laplace-smoothed** `(wins+1)/(total+2)` rather than the raw
`wins/total`: a single attempt is 0-or-1 noise, so a lone failure scores 1/3
(not 0) and a lone win 2/3 (not 1), converging to the empirical rate as
receipts accumulate. `af cost`'s TRUST column deliberately shows the RAW rate
— measured data stays measured; the smoothed mean is the routing term only.

### 8.2.2 Tie-breaking rules

On a score tie within `SCORE_TIE_EPSILON` (1e-9):
1. **Effective cost basis** — the cheaper basis wins (via `cost::compare` on
   `effective_basis`, i.e. the worker's own declaration or else the campaign's
   assumed price; only when an ordering exists; incomparable bases fall
   through)
2. **Mean duration** — strictly lower mean duration wins (missing duration
   never swaps; treats `None` as "no history", not zero)
3. **Config order** — the worker that appears first in `workers.json` wins

Ordering principle: **measured trust > effective cost basis > measured
duration**.
Duration is a tie-break only, never a score term, because wall-clock is
confounded by task difficulty and would penalize trusted workers given hard
tasks.

### 8.2.3 Verdict vs non-verdict outcomes

Only `"merged"` and `"failed"` outcomes count as **verdicts** on worker
reliability. Excluded from all trust calculations:
- `"interrupted"` — attempt lost when orchestrator died; no agent result
- `"recovered"` — pre-dispatch reuse merged work that was already paid for;
  no agent ran

`Receipt::counts_as_verdict()` encodes this; `af cost` excludes both from its
WINS/TOTAL denominator and trust percentage.

### 8.2.4 Failure class: whose fault was it?

A `failed` receipt also carries `failure_class`, and the answer decides what
the attempt costs beyond itself:

| Class | Meaning | Consequence |
|---|---|---|
| `agent` | The work was judged wrong, missing, or out of scope | Spends the retry budget |
| `infra` | The environment failed; no verdict on the work exists | Cools the worker down; a gate-infrastructure failure ALSO earns a budget credit |

Classification is **two-tier**, and the order matters:

1. An acceptance-gate failure is decided by the gate's OWN evidence — a host
   fault in its output (`no space left on device`, `StorageFull`,
   `os error 28`, `command not found`), an exit status the gate binary could
   not produce by rejecting work (126, 127, 128+), or no exit status at all
   (the accept timeout killed it) → `infra`. Anything else the gate printed,
   including nothing at all, is a **verdict** → `agent`.
2. Every other reason is decided by its controlled prefix and the agent's own
   diagnosis line — never by the gate's output.

The second rule is a correction, not a refinement: the signals used to be
matched against the whole reason string, so a gate that merely PRINTED `cannot`
while rejecting the work flipped a real verdict to `infra`. A gate that ran
and rejected work is a verdict whatever it said; a gate that could not run is
infrastructure whatever the work looked like.

### 8.2.5 Budget credits

A failure that produced no verdict should not consume the worker's budget —
but a boundless exemption is a retry loop. `TaskStatus::budget_credit` raises
the attempt CEILING by one for a gate-infrastructure failure, and by one for
each of the first two interruptions of a task, capped at
`BUDGET_CREDIT_MAX = 2` each. Attempt numbers stay monotonic: a credit never
renumbers or refunds an attempt, and cost totals still include it. A
permanently broken host and a crash loop therefore both converge, at
`max_attempts + 2` rather than `max_attempts`.


## 8.3 Scope Enforcement

### 8.3.1 glob matching

Scope entries are file globs. `scope_overlap(a, b)` (pure, no regex) determines
if any two patterns overlap:
- Exact match → overlap
- Prefix match on the literal part before any `*`/`?` → overlap
- Example: `src/*.rs` overlaps `src/lib.rs`, `src/main.rs`; does NOT overlap
  `tests/*.rs`

### 8.3.2 Checkpoints

At gate time, `changed_paths` = `git diff --name-only <base>...<branch>`
(committed changes only). `scope_violations` checks every changed path against
the task's `scope` globs. Non-empty violations → `Failed` with the file list.

An agent that edits but never commits is now **caught**: T1 of round 13
commitsthe dirty worktree BEFORE judging, so scope check, gate, and merge all
judge exactly the same committed tree.

**Fail-fast (round 18)**: the builtin harness additionally rejects a `write`/
`edit` whose target lies outside `scope` at TOOL-CALL time — the model sees
the error as the tool result and can correct course, so a scope violation
often costs seconds instead of a full attempt. The end-of-attempt check
remains as the backstop for `bash`-tool writes and CLI workers (a `bash`
command can always write anywhere). Readonly tasks (`readonly: true`) reject
every `write`/`edit` and complete on a normal agent stop without gate or
merge.

### 8.3.3 The `touch` contract (ADR-12)

Optional `Task.touch: Vec<String>` declares which files the task intends to
edit. `config::validate` rejects a task whose `touch` entry is not covered by
any `scope` entry at **config time** — a safety net for the common mistake
of widening the prompt but forgetting to widen the scope.

`touch` is advisory; the gate is the legal contract. A task with `touch`
missing a file that the agent changes still fails gate if the file is out of
scope.

## 8.4 Honest Success (round 13)

A `Merged` outcome **must mean the work is in the base branch**. The harness:

1. Commits a dirty worktree before judging
2. Fails an attempt that produces **0 commits ahead** of base
   (`"agent produced no change"`)
3. Verifies `branch_merged_into_head` (tip is ancestor of HEAD) before
   reporting `Merged`

These three checks close:
- The **false green** (dirty file judges green, merge carries nothing)
- The **scope-enforcement bypass** (uncommitted out-of-scope edit invisible
  to scope check)
- The **zero-change false success** (empty task needs `manual: true`)

A campaign can extend the same honesty to the **goal** (ADR-17): `goal.done`
is a shell gate run from the repo root once every in-scope task is `Done`.
A green board whose gate fails is **not** success — `af run` consults the
director (if declared) and otherwise exits `4`, printing the gate's output.
The director is advisory: it can add/revise tasks and re-arm a failed one
with a hint, each validated and journaled (`<state dir>/director.jsonl`),
never mark work done or merge — new work passes through the same gate,
scope check and merge as hand-written work, and the director's spend is
ledgered under the synthetic task `__director__`.

## 8.5 Work Preservation

On **every failure path** the attempt's committed work is preserved in a branch
named `<branch>-rejected-[<attempt>-]<unix-ts>[-<n>]`:

- **11 arms** in `execute::execute_attempt` call `preserve_work` / `preserve_and_note`
- `worktree::heal` at startup archives before removing stale worktrees
- Archive name encodes: task id (prefix), attempt number, unix timestamp,
  optional collision suffix
- Legacy 3-field format (`<prefix>/<id>-rejected-<unix-ts>`) is backward
  compatible via parser disambiguation (field ≥ 1_000_000_000 = timestamp)

`af clean [--dry-run]` removes archived branches matching the `<prefix>`;
`af recover --task ID [--attempt N] [--dry-run]` selectively re-validates
and merges them.

### 8.5.1 Resuming, not just preserving

Preserving work is only half the value: an archive nobody reads is still a
re-derivation. Two paths start an attempt AT an archive instead of from an
empty tree — a **turn-cap continuation**, and the attempt that replaces an
**interrupted** one (whose work `heal` archives before clearing the branch,
naming it on the `interrupted` receipt).

The seed is chosen by `execute::seed_from_archives`: the task's newest
archive whose committed work the task's CURRENT `scope` covers, decided by
the same matcher pre-dispatch reuse uses and **never** by the acceptance gate
(the gate judges the result like any other commit). Scope decides
seedability; an out-of-scope archive is named in the prompt instead. Every
choice here is best-effort — a git error costs an opportunity, never an
attempt.

The prompt states which case applies: the work is already in the worktree
(and the archive it was cut from), an archive exists but was not seeded (its
name plus the restore command), or nothing was kept. The instruction is
advice, never a shortcut.

## 8.6 Recovery Ledger

When `af recover` or `af run`'s auto-reuse merges an archived branch:

1. A `recovered` receipt is appended (outcome `"recovered"`,
   `wall_clock_s: 0.0`, records the (task, attempt) of the failed receipt
   it reclaims)
2. `af cost` pairs each `recovered` with the corresponding `failed` receipt
   by `(task, attempt)`
3. The `RECOVERED:` line shows the count and reclaimed seconds (sum of
   paired failed receipts' wall-clock)
4. Those failed receipts are **excluded from WASTED** — they were paid for
   once, merged, and are not lost

This is bookkeeping: recovery is NOT a new attempt (no agent ran, no worker
slots).

## 8.7 Cost Model

### 8.7.1 `Basis` enum

A worker declares its expense metric explicitly; `f64` is incommensurable across
models:

```rust
pub enum Basis {
    Priced(f64),    // $ per million tokens
    Sized(f64),     // parameter count in billions (size proxy)
}
```

**No conversion.** `compare(a, b)` returns `None` when variants differ; never
invents a conversion rate between dollars and parameters.

### 8.7.1a The effective-basis ladder

A worker with no declaration of its own is not simply left out of comparison:
`cost::effective_basis` applies the ladder

```text
own price_per_mtok_usd  >  own params_b  >  assume_price_per_mtok_usd  >  None
```

so a campaign-wide assumed price makes an undeclared worker comparable
instead of neutral. The assumption is the LAST rung — a worker that declares
anything knows more about itself than a campaign-wide guess — and it never
converts a price into a parameter count. An unusable assumed price (non-finite
or non-positive) is a load-time error, and defensively the pure function
still refuses to fabricate a basis from it. `Config::resolve_effective_basis`
is the single place the ladder is applied, so the router, the cost report and
the JSON Lines export cannot disagree; the report marks an assumed basis as
assumed rather than letting a guess read as a declaration.

### 8.7.2 Truthfulness ladder

For each receipt, expense is folded most-truthful-first:

1. **Measured** — `cost_micros: Some(u64)`. Provider's own report in
   micro-USD. Outranks every declared basis for its attempt.
2. **Estimated dollars** — declared price × recorded tokens. Minimum
   computable assumption.
3. **Ratio** — declared `params_b` relative to cheapest `Sized` basis.
   Proportional proxy, never dollars, incommensurable with measured.
4. **Unknown** — no declared basis, no provider report. Rendered as `-`; not
   zero, not invented.

The report rows show truthfulness: measured receipts in a task row yield
`$X.XXXX` cells; estimated rows show `~$X.XXXX`; purely relative rows show
`Y.XXx`.

### 8.7.3 Provider limitation

Every real provider tested reports `usage.cost.total: 0` (confirmed rounds
9–14). The measured path is therefore exercised only via the stub agent's
`FAKE_AGENT_JSON_COST` knob. Real campaigns show `-` for cost until providers
ship non-zero amounts.

## 8.8 Sandbox (ADR-10)

The agent child is **untrusted**. Three layers:

1. **Env allowlist**: empty environment + system basics + `api_key_env`
   for the dispatched worker only + whitelisted vars from
   `AF_AGENT_ENV_PASSTHROUGH`. Other workers' keys and orchestrator secrets
   are withheld.
2. **Git hygiene**: `GIT_TERMINAL_PROMPT=0`; `credential.helper=""` to
   prevent auth hangs/theft.
3. **Wrapper seam**: `AF_SANDBOX_CMD` prepends a user-provided wrapper
   command (e.g. `firejail`, `bubblewrap`) to the agent argv. Real
   filesystem/network containment is delegated to this layer. A declared
   wrapper is verified at launch preflight: a program that is not installed
   contains nothing, and `af run` refuses to start rather than let an
   operator believe the agent was contained while it ran with the
   orchestrator's full filesystem view.
4. **Per-attempt scratch home**: the agent's `$HOME` is a per-attempt
   directory under the state dir, not the orchestrator's. The env allowlist
   withholds VARIABLES; the scratch home withholds the FILESYSTEM the agent
   could otherwise read through the real home (SSH keys, cloud credentials,
   other campaigns' state). `AF_AGENT_HOME=orchestrator` opts out, logged on
   every attempt that uses it.

`af` itself does NOT provide OS-level sandboxing and remains dependency-free.

### 8.8.1 The remote trust boundary

The allowlist above governs the agent process `af` spawns. It does **not**
cross ssh: a `host` worker (`af remote-work`) and any wrapper that runs the
agent on another machine (the big-pickle fleet wrapper) execute the agent
outside the orchestrator's process sandbox. The remote session's containment
is the wrapper's responsibility — `env -i` plus a clean per-host `HOME`/`TMPDIR`
is the established pattern (see `scripts/af-big-pickle-remote.sh`) — and an
operator must keep it. Host keys for fleet ssh are trust-on-first-use by
default (`StrictHostKeyChecking=accept-new`); pin them (`UserKnownHostsFile`)
for any fleet whose hosts are not re-imaged frequently.

### 8.8.2 Attempt lifecycle instrumentation

Four runtime behaviors close the waste classes measured across campaigns
(each pinned by `openspec/changes/af-selfimprove-r1`):

- **Receipt heartbeat**: the orchestrator touches `heartbeat_unix` on an
  in-flight attempt at every poll tick. An interrupted attempt with a
  heartbeat reports `heartbeat − dispatched_at` — a bounded estimate — in
  `af cost`'s INTERRUPTED line; receipts from before the field keep the
  "time since dispatch (upper bound)" wording.
- **Infra cooldown (one turn)**: a worker whose LAST verdict attempt failed
  with the `[infra]` classification is skipped for exactly one dispatch
  turn (never when it is the only enabled worker; trust scores untouched).
  A broken provider is not handed the very next task.
- **Per-task `agent_timeout_s`**: a task may size its own agent timeout.
  Precedence: `AF_AGENT_TIMEOUT_S` env > task > `defaults.agent_timeout_s`
  > 3600. af-evidence sized its campaigns at 5400 s and lost five healthy
  attempts to the 3600 default before this knob existed.
- **Split hint**: a task whose last TWO attempts both died at the turn cap
  is tagged `[split? max_turns hit twice — consider deps]` on the status
  board and named in the postmortem. Kept-work seeding already resumes the
  attempt; the hint tells the operator the task is too big for one worker
  turn and should be split (deps, narrower scope).

## 8.9 Multi-repo (ADR-11)

`repos.json` maps task ids or patterns to repository roots. Per-task resolution:
- If `task.repo` is set, use that repo
- Else fall back to `AF_REPO_DIR` (or `repo_dir` in settings)

Deps stay a **global DAG** across all repos. Worktree/branch/merge target the
resolved repo. Merges are globally serialized (one `MergeLocks` map per
process) — correct for any repo count.

Multi-repo transactional merges are a v2 candidate (see
`docs/multi-repo-design.md`).

## 8.10 Atomic persistence (ADR-3)

- **Single writer process**: `state/state.lock` records pid; dead pid →
  reclaim lock
- **Atomic writes**: temp file (`<name>.tmp-<pid>-<seq>`) → fsync → rename
  over final path; temp removed on failure
- **Append-only receipts**: one receipt per attempt; unique temp filename →
  fsync → rename ensures no two receipts overwrite
- A torn state file is reported at load time; `af run` refuses to start
  until it is fixed; a torn receipt is reported as a warning, never blocks
  the cost report

## 8.11 Receipts as Episodic Memory (ADR-13)

Every attempt records:
- `task`, `attempt`, `worker`, `model`, `wall_clock_s`, `tokens` (optional),
  `ts` (unix), `outcome` (string), `error` (first line, optional),
  `cost_micros` (optional)
- Filename: `state/receipts/{task}-{attempt}-{ts}-{nanos}x.json`

Retry prompts (attempt ≥ 2) render the task's earlier failures so the agent
avoids repeating them. Cross-task episode recall is intentionally deferred
until tasks have types.

## 8.12 Polling with wake-on-completion

`af run` polls every `AF_POLL` seconds (default 15). After each attempt
finishes, the orchestrator **wakes the poller** immediately via in-process
state, so the loop never waits the full interval when actual work is queued.
This reduces average dispatch latency from O(poll) to O(1) for most of a
campaign (round 8: reduced 60s → 4.5s on the E2E corpus).

## 8.13 Stall watchdog and wall-clock budget

- **Stall watchdog** (`AF_AGENT_STALL_S`): kills an agent that produces no
  output for the configured window; distinct from total timeout
- **Wall-clock budget** (`AF_MAX_WALL_CLOCK_S`): stops the entire campaign
  early when the wall-clock exceeds the budget; exit code 3
- Both are independent. A zero value disables each feature.

## 8.14 Auto-reuse (round 13)

Before dispatching an agent for a task, `af run` looks for the newest archived
branch of that task whose changed paths satisfy the task's CURRENT scope.
When one qualifies, it re-runs the gate and merges it without invoking an
agent. Default ON; `AF_NO_REUSE=1` disables it. Use case: operator widens the
scope after a scope-failure; the archived work passes the widened scope and
can be merged for zero agent spend.

## 8.15 Branch and gate hygiene (af-selfimprove-r2)

Three concepts keep a fleet's residue bounded — one per waste class measured
on 2026-12-22 (docs/af-usage-feedback.md §16).

### 8.15.1 Attempt-branch lifecycle: merged is deleted, finished is pruned

A task branch (`<prefix>/<id>`) has a bounded life with exactly two exits:

- **attempt → merge → deleted** — once the acceptance gate passes and the
  merge lands on the repo's base branch, the run loop deletes the attempt
  branch best-effort (`git branch -D`, `worktree::drop_branch`). The receipt
  already records the merge commit and the merge commit is on the base, so
  the branch carries no unique provenance; a git error here never fails the
  run.
- **reject → archive → pruned** — unchanged (§8.5): every failure path
  preserves the work under `<prefix>/<id>-rejected-<ts>[-<n>]`, and pruning
  an archive is always an EXPLICIT operator act (QR#1). `af clean` prunes
  within the current campaign only; `af clean --all` extends the sweep to
  FINISHED campaigns — merged-attempt leftovers and rejected archives across
  every configured repo. The keep rule in both is the union of tasks marked
  Running in ANY nearby campaign state dir, and `--dry-run` lists first.

The lifecycle is branch-only bookkeeping: it never touches receipts,
run-state or routing. It is orthogonal to the router's one-turn infra
cooldown (a worker whose last receipt is `[infra]` is skipped for one
dispatch turn): the cooldown paces dispatch, the prune reclaims disk —
neither can undo the other.

### 8.15.2 A silent gate is still a verdict — and now it speaks

An accept chain built from `grep -q` prints NOTHING when it rejects work, so
the historical receipt read `(gate produced no output; exit 1)` with no clue
which command produced it. The verdict semantics are locked (flipping the
silent case to `infra` would repeat the EV-5-DOCS lesson — it is a REAL
`agent` verdict); only the diagnostics changed:

- the failure reason now carries the verbatim accept command after the
  marker (`; accept command: <cmd>`, ≤ 200 chars, cut on a char boundary),
  so receipt, retry prompt and postmortem all show what ran;
- config load warns (never fails) on a plain bash accept containing
  launcher template tokens (`{{`/`}}` — they are substituted before the
  shell sees the command, and a brace typo mangles it into a silent syntax
  error) and on an accept whose final stage is a quiet grep (`-q`/`-c`).

### 8.15.3 Base visibility: done is not evidence the base moved

Every attempt is pinned to a base branch (ISSUE-5A), so the report can name
it: `af status` shows a `BASE` column per row (`-` when unset) and tags
`[base not adv]` when the task's latest merge commit is conclusively not an
ancestor of the base tip (`git merge-base --is-ancestor`); the postmortem
prints the same check per repo. The flag appears only when the check is
conclusive — an unreachable repo or missing branch stays silent rather than
crying wolf.
