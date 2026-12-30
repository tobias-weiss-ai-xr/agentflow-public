# state Specification

## Purpose
TBD - created by archiving change rust-orchestrator. Update Purpose after archive.

## Requirements

### Requirement: Status persistence

`af` SHALL persist task status (`ready`/`running`/`done`/`failed`) as JSON so a killed orchestrator loses no completed work. State SHALL be written atomically (temp file + rename) and updated before each visible transition.

#### Scenario: crash between gate and merge recording

WHEN the orchestrator is killed after a merge
THEN on restart the task is seen as `done` and not re-dispatched.

#### Scenario: torn write never corrupts

WHEN a write is interrupted at any point
THEN the existing state file remains valid JSON (atomic rename).

### Requirement: Resume and self-heal

On startup `af` SHALL read persisted state, discover already-merged branches, remove orphan worktrees from dead attempts, and continue dispatching remaining tasks from `done` state.

#### Scenario: restart continues

WHEN `af run` is restarted after a partial run
THEN finished tasks are not re-run and remaining tasks continue.

#### Scenario: orphan worktrees cleaned

WHEN a worktree exists for a dead/failed attempt with no running process
THEN startup removes it.

### Requirement: Cost receipts

Each attempt SHALL append a receipt (task id, attempt number, worker, model, wall-clock elapsed, agent-reported tokens if available) to `state/receipts/` — every attempt end, including failed attempts (wall-clock truth, ADR-9). Receipts carry `outcome` (`"merged"` | `"failed"` | `"interrupted"` | `"recovered"`) and `error: Option<String>` — the first line of the attempt's failure reason, capped at 200 characters, `None` for merged attempts; EXCEPT for a failure whose reason begins `acceptance gate failed`, whose `error` SHALL be the LAST up to 200 characters of the gate's combined output (boundary-aware, whole lines), or the marker `(gate produced no output; exit N)` when the gate wrote nothing — so retry prompts and `af status` show the real reason at the END of the gate run, not its first banner line. Receipts written before this change SHALL deserialize with outcome `"merged"` and `error = None`. Receipts also carry `cost_micros` — the provider's OWN reported cost for the attempt, as integer MICRO-USD (so the ledger carries no float drift), recorded ONLY when the transcript's `usage.cost.total` is finite and STRICTLY POSITIVE: a reported `0` means "not tracked" (every provider tested here reports exactly 0, indistinguishable from a genuinely free run) and is recorded as `None`, never as a measured free run; a missing `cost`, a `cost` that is not an object, or a `total` that is a string, negative, or NaN is `None` as well. Receipts written before this change SHALL deserialize with `cost_micros = None`. `af cost` SHALL aggregate receipts (last run, since date, or per task).

When startup heal finds a stale `running` attempt whose durable agent
outcome cannot be resumed (it must re-run the agent — phase `Spawned`, a
legacy state file with no phase, or missing resume artifacts), `af` SHALL
append an `interrupted` receipt for that lost attempt. Dispatch SHALL
persist the attempt's identity in the task state in the same save that
marks the task `running` — BEFORE the agent spawns — as two optional
fields: `attempt_started_ts` (the unix timestamp the running attempt was
dispatched) and `attempt_worker` (the worker it was dispatched to), so a
killed orchestrator still leaves behind who was running and when the
attempt started. When that identity is present, the healed receipt SHALL
name the persisted worker, name the configured worker's model (`unknown`
when that worker is no longer in the config — a healed attempt must never
claim a model nobody recorded), carry `wall_clock_s` = time since dispatch
— an UPPER BOUND, because the exit time is unknowable — and an `error`
saying the duration is the time since dispatch and an upper bound. When
the identity is absent (a state file from before this change, or a crash
before the first dispatch save), the receipt keeps the placeholder
behaviour: worker `unknown`, model `unknown`, `wall_clock_s` 0.0, and an
`error` explaining that the orchestrator exited mid-attempt and the
duration is unknown. Either way `interrupted` is NOT a verdict on the
worker: `Receipt::counts_as_verdict` SHALL be false for it, every trust
statistic SHALL exclude it from both the numerator and the denominator,
and the cost report SHALL NOT footnote the now-named worker as missing
from the config. A resume that finishes from durable state (phase
`AgentDone` or `GatePassed`) is not lost and records no `interrupted`
receipt.

#### Scenario: receipt appended per attempt

WHEN an attempt finishes
THEN a receipt record exists for it.

#### Scenario: cost aggregates receipts

WHEN receipts exist for a run
THEN `af cost --last` prints total elapsed and per-task breakdown.

#### Scenario: failed attempts are recorded

GIVEN a task whose agent exits non-zero twice, then merges on attempt 3
WHEN receipts are loaded
THEN there are 3 receipts for the task with outcomes
`failed, failed, merged`.

#### Scenario: legacy receipts stay loadable

GIVEN a receipts file from before this change (no `outcome` field)
WHEN receipts are loaded
THEN outcome is `"merged"` and `af cost` output is unchanged.

#### Scenario: failed receipt carries the reason

GIVEN an agent that exits 7
WHEN the attempt's receipt is loaded
THEN `error` contains the failure's first line.

#### Scenario: legacy receipts parse with no error

GIVEN a receipt file from before this change
WHEN receipts are loaded
THEN `error` is `None`.

#### Scenario: A reported cost is captured and a zero is not

GIVEN an agent whose JSON transcript reports a positive `usage.cost.total` (USD) on its final usage event
WHEN the attempt's receipt is loaded
THEN `cost_micros` equals that amount in micro-USD and the task log's usage line appends it as `($0.0123)` with four decimals; and a transcript whose `cost.total` is 0 records `cost_micros` `None` with the usage line unchanged — a reported zero is not a measurement, so it is never recorded as a free run.

#### Scenario: interrupted attempts are recorded as non-verdicts

GIVEN a task left `running` by a killed orchestrator with no durable resume artifacts
WHEN the next `af run` heals the stale attempt by re-running the agent
THEN an `interrupted` receipt naming the task and attempt exists with `wall_clock_s` 0.0 and an `error` explaining the duration is unknown, and `Receipt::counts_as_verdict` is false for it.

#### Scenario: a healed receipt names the worker and an upper-bound duration

GIVEN a task left `running` by a killed orchestrator whose persisted state carries `attempt_worker` and `attempt_started_ts`
WHEN the next `af run` heals the stale attempt by re-running the agent
THEN the `interrupted` receipt names that worker and its configured model, carries a `wall_clock_s` at least the time since dispatch with an `error` saying the duration is an upper bound, and still does not enter any `WINS/TOTAL`.

#### Scenario: a state without attempt identity heals with the placeholder

GIVEN a task left `running` by a killed orchestrator whose persisted state carries neither `attempt_worker` nor `attempt_started_ts`
WHEN the next `af run` heals the stale attempt by re-running the agent
THEN the `interrupted` receipt records worker `unknown` and `wall_clock_s` 0.0 with an `error` explaining the duration is unknown.

#### Scenario: gate-failure receipts carry the failing tail

GIVEN an agent whose change fails the acceptance gate (the gate's combined output ends in `YAML-FAIL k8s/openedusuite/deploy-drawio.yaml` after a long banner)
WHEN the failed attempt's receipt is loaded
THEN `error` starts with `acceptance gate failed (exit 1):` and ends with the gate output's last line `YAML-FAIL k8s/openedusuite/deploy-drawio.yaml`, not the banner's first line.

#### Scenario: silent gate failure names the missing output

GIVEN a gate that exits non-zero having printed nothing
WHEN the failed attempt's receipt is loaded
THEN `error` is `acceptance gate failed (exit N): (gate produced no output; exit N)`.

### Requirement: Recovered receipts

When `af recover` or `af run`'s pre-dispatch reuse merges an archived rejected
branch, `af` SHALL append a `recovered` receipt — a NEW record; the failed
receipt whose work was recovered SHALL never be rewritten or deleted (history
is append-only). The marker SHALL carry the task id and the ARCHIVED ATTEMPT's
number parsed from the branch name (`<prefix>/<id>-rejected-<attempt>-<ts>`;
`0` for a legacy branch name that carries no attempt), `wall_clock_s` 0.0
(no agent ran), and the worker and model of the failed receipt it pairs with
(same task and attempt) when that receipt is still on disk, `unknown`
otherwise. `Receipt::counts_as_verdict` SHALL be false for a `recovered`
receipt, so it never enters `WINS/TOTAL` and never contributes to `MEAN_S`.

#### Scenario: a recovered receipt pairs with the failed attempt

GIVEN an archived rejected branch named for attempt `N` of a task and the failed receipt of attempt `N` on disk
WHEN `af recover` merges it
THEN a `recovered` receipt for attempt `N` exists with `wall_clock_s` 0.0 and the failed receipt's worker and model, the failed receipt is unchanged, and `Receipt::counts_as_verdict` is false for the marker.

### Requirement: Failure class on receipts

Every `failed` attempt SHALL record a `failure_class` on its receipt:
`"infra"` when the harness, transport, or environment failed (provider
error, transport abort or connection reset, agent timeout, stall watchdog,
missing binary, kill, git/io error, an agent that produced no output at
all, or a native-harness failure such as a turn cap) — the worker did not
fail, the infrastructure did — and `"agent"` when the agent's work itself
was determined to be wrong or missing (a non-zero exit whose output names no
infra signal, acceptance-gate failure, scope violation, zero committed
change, or a merge-verification failure). `failure_class` SHALL be `None`
for non-failed receipts (`merged`/`verified`), for `interrupted` and
`recovered` bookkeeping receipts, and for legacy receipts written before
this field existed (which SHALL deserialize with `failure_class = None`).

The failure reason SHALL be the agent's OWN diagnosis, not only its exit
wrapper: when a CLI worker exits non-zero WITHOUT committed work, af SHALL
append the agent's diagnosis line to the reason (`agent exited NonZero
(code 1); last output: <line>`, ANSI escapes stripped, the line capped at
160 characters). The diagnosis line is the FIRST non-empty line of the
agent's combined output that names an infra signal, falling back to the
last non-empty line when none does — because CLIs follow the cause
(`No API key found for openai.`, `Request was aborted`) with remediation
hints and a docs path, and the cause, not the pointer, belongs on the
receipt; when the agent wrote nothing
at all, the reason SHALL be `agent produced no output (exit N) after Ts`.
The reason's historical prefix (`agent exited …`) SHALL be byte-identical so
existing matching is unaffected; the suffix is additive. Native-harness
workers already carry their precise cause (`harness: <e>`).

Classification SHALL be decided by a single shared function over the
attempt's failure reason, so the persisted receipt and the live router
always agree. The function SHALL recognise the transport vocabulary agents
emit in practice (`aborted`, `empty response`, `rate limit`, `429`, `503`,
`overloaded`, `socket`, `eof`, `reset by peer`, `dns`, `api key`, `not
found for provider`, `no output`) in addition to the
harness/timeout/stall/missing/kill/cannot/provider/connection signals.
Those signals SHALL be matched against the REASON'S OWN CONTROLLED TEXT
only — the prefix af writes (`agent exited NonZero …`, `agent produced no
output …`, `harness: …`, `worktree add failed …`, `acceptance gate
failed (exit N): …`) plus, for a non-zero CLI exit, the agent's diagnosis
line — and NEVER against the acceptance gate's output tail: a gate that
merely prints `cannot`, `missing`, `timeout` or `connection` while
rejecting the work produced a VERDICT and SHALL be classified `"agent"`.
Separately, a gate failure SHALL be classified `"infra"` when its own
evidence says the GATE could not evaluate the work: a tail naming `no
space left on device`, `StorageFull`, `os error 28`, or `command not
found`; a gate exit status of `126`, `127`, or `128` and above (the gate
binary could not run or died to a signal); or a gate with no exit status
at all (killed by the accept timeout). An EMPTY gate output with an
ordinary exit status is not gate-infrastructure — a silent gate that
rejects is still a verdict (a chain of `grep -q` behaves exactly so).
`Receipt::counts_as_verdict` SHALL be false for an `infra`-classified failed
receipt, so every trust statistic excludes it from both the numerator and
the denominator — an infra failure must never lower a worker's trust. An
`infra` failure SHALL still count against the task's
`attempts`/`max_attempts` retry budget (the attempt truly happened) and
against cost totals (the tokens were spent); only the trust statistic
ignores it. The one exception is a GATE-infrastructure failure: the
agent's work was done and nothing judged it, so the task's effective
attempt ceiling SHALL rise by one per such failure, at most twice per
task — a broken gate host must not make a task unfinishable, and an
endlessly broken one must not become a retry loop. The credit raises the
ceiling; attempt NUMBERS stay monotonic (no attempt is renumbered or
refunded) and cost totals still include the attempt.
`af status --json` SHALL surface each task's most recent
`failure_class` (`null` when the task has no failed receipt).

#### Scenario: infra failures are not trust verdicts

GIVEN a worker whose only recorded attempt failed with `failure_class: "infra"`
WHEN trust statistics are computed
THEN the receipt is excluded from both the numerator and the denominator: the worker shows no failed verdict, and the receipt does not lower its trust.

#### Scenario: agent failures remain trust verdicts

GIVEN a worker whose only recorded attempt failed with `failure_class: "agent"`
WHEN trust statistics are computed
THEN the receipt counts as a verdict exactly as before and lowers the worker's trust.

#### Scenario: provider-signal reasons classify as infra

WHEN a failed attempt's reason names a harness, timeout, stall, missing binary, kill, or cannot/connection/provider signal
THEN the receipt's `failure_class` is `"infra"`.

#### Scenario: work-judgement reasons classify as agent

WHEN a failed attempt's reason names a non-zero agent exit, gate failure, scope violation, zero commits, or merge-verification failure
THEN the receipt's `failure_class` is `"agent"`.

#### Scenario: a CLI transport abort is infra

GIVEN a CLI worker exits with code 1, prints `Request was aborted`, and commits nothing
WHEN the receipt is written
THEN `error` begins `agent exited NonZero (code 1); last output: Request was aborted`
AND `failure_class` is `"infra"`.

#### Scenario: a CLI failure with an ordinary error is the agent's

GIVEN a CLI worker exits with code 1, prints `Error: file not found: foo.rs`, and commits nothing
WHEN the receipt is written
THEN `error` carries `last output: Error: file not found: foo.rs`
AND `failure_class` is `"agent"`.

#### Scenario: a silent CLI death is named

GIVEN a CLI worker exits non-zero, writes nothing, and commits nothing
WHEN the receipt is written
THEN `error` is `agent produced no output (exit N) after Ts`
AND `failure_class` is `"infra"`.

#### Scenario: a CLI crash report with a trailing docs pointer names the cause

GIVEN a CLI worker exits with code 1, prints `No API key found for openai.` followed by remediation hints and a documentation path, and commits nothing
WHEN the receipt is written
THEN `error` carries the cause line (`No API key found for openai.` or `not found for provider`), never the documentation path
AND `failure_class` is `"infra"`.

#### Scenario: legacy failed receipts stay verdicts

GIVEN a failed receipt written before `failure_class` existed (deserializes with `failure_class: None`)
WHEN trust statistics are computed
THEN it counts as a verdict exactly as before (backward compatible).

#### Scenario: status json surfaces the failure class

WHEN `af status --json` runs for a task whose latest failed receipt carries a `failure_class`
THEN the task's JSON carries that class, and `null` when the task has no failed receipt.

#### Scenario: a gate verdict is never reclassified by its own output

GIVEN an attempt whose reason is `acceptance gate failed (exit 1): error[E0425]: cannot find value` (the gate ran and rejected the work)
WHEN the receipt is written
THEN `failure_class` is `"agent"` — the gate's words do not override its verdict.

#### Scenario: a gate that could not run is infrastructure

GIVEN attempts whose gate failed with every test panicking `StorageFull`, with exit status `127`, or with no exit status because the accept timeout killed it
WHEN the receipts are written
THEN each `failure_class` is `"infra"`.

#### Scenario: a silent gate is still a verdict

GIVEN an attempt whose reason is `acceptance gate failed (exit 1): (gate produced no output; exit 1)`
WHEN the receipt is written
THEN `failure_class` is `"agent"` and the attempt counts against the budget as any gate failure.

#### Scenario: a gate-infrastructure failure does not spend the budget

GIVEN `max_attempts = 3` and a task whose attempts 1 and 2 both fail as gate-infrastructure
WHEN the task is considered for a retry
THEN attempts 3, 4 and 5 may all start (ceiling 3 + two credits); should a third gate-infrastructure failure follow, it consumes the budget like any infra failure, and the receipts keep the attempt numbers 1, 2, 3, … without gaps or repeats.

### Requirement: Single-writer state lock

`af run` SHALL acquire an exclusive lock on its state directory before reading
or writing state, so two orchestrators can never clobber one `run-state.json`.
`Store::acquire_lock` SHALL create `<state_dir>/.lock` atomically
(O_CREAT|O_EXCL) recording the owning process id, and SHALL return a
`LockGuard` that releases the lock when dropped. When the lock is already held
by a live process, acquisition SHALL fail with an error naming the owning pid
and `af run` SHALL exit with status 2. A lock whose recorded pid is no longer
alive SHALL be reclaimed.

#### Scenario: second writer is rejected naming the owner

WHEN one `af run` holds the state lock and a second `af run` targets the same state directory
THEN the second acquisition fails with an error naming the owning pid and the second process exits 2.

#### Scenario: lock is released on drop

WHEN the lock-holding `af run` ends and its `LockGuard` drops
THEN the `.lock` file is removed and the next `af run` acquires the directory.

#### Scenario: stale lock is reclaimed

GIVEN a `.lock` file whose recorded pid is no longer alive
WHEN `af run` starts
THEN it reclaims the lock and proceeds.

### Requirement: Attempt phase journal

`af` SHALL journal each attempt's furthest phase to persisted state at the
effect boundaries — `Spawned` after the worktree exists and the agent is about
to run, `AgentDone` after the agent's change is committed and in scope, `GatePassed`
after the acceptance gate passes, and `MergeBlocked` after a gate-passing attempt
could not be merged for a non-conflict reason (see `worktree`: "A blocked merge
parks the attempt instead of spending it") — with the phase serialized in
`snake_case`. On startup, each stale `running` attempt SHALL resume from its
journaled phase so a crash never re-runs the non-replayable agent step:
`Spawned` (or a legacy state file with no phase) SHALL re-run the agent,
`AgentDone` SHALL re-run only the acceptance gate then merge, `GatePassed` SHALL
re-run only the idempotent merge, and `MergeBlocked` SHALL retry only the merge
(never the agent, never the gate).

#### Scenario: phase boundaries persist at every step

WHEN an attempt completes successfully
THEN persisted status shows the attempt reached at least `AgentDone` and the phase serializes snake_case.

#### Scenario: crash after agent done resumes at the gate

GIVEN persisted phase `agent_done` for a stale running task
WHEN `af run` restarts
THEN it re-runs only the acceptance gate and merges the committed branch without invoking the agent.

#### Scenario: crash after gate passed merges only

GIVEN persisted phase `gate_passed` for a stale running task
WHEN `af run` restarts
THEN it re-runs only the merge — no agent and no gate — and the merge is idempotent if the branch already landed.

#### Scenario: legacy state resumes by re-running the agent

GIVEN a persisted running task whose state file predates the journal and has no phase field
WHEN `af run` restarts
THEN the phase defaults to `Spawned` and the attempt re-runs the agent.
#### Scenario: crash while merge-blocked retries only the merge

GIVEN persisted phase `merge_blocked` for a stale running task
WHEN `af run` restarts
THEN it retries only the merge — no agent and no gate — and the task is `done` when it lands.

### Requirement: Storage backend conformance suite

`af` SHALL define a `StateStore` persistence interface — `status_file`, `load`,
`save`, `append_receipt`, `load_receipts` — and SHALL provide a reusable
conformance suite that any backend must pass. The suite SHALL assert that a
torn write never corrupts the readable status file, that receipts are
append-only (equal keys never overwrite one another), that `load_receipts`
returns receipts ordered by timestamp — and, within one timestamp, in the
order they were appended — and that a saved status map round-trips
through a fresh handle. The shipped JSON `Store` SHALL pass the suite.

#### Scenario: torn write never corrupts

WHEN a status write is interrupted and a partial temp file is left behind
THEN loading the store returns the last complete map and never the partial file.

#### Scenario: receipts are append-only

WHEN two receipts with the same task, attempt and timestamp are appended
THEN both are present when receipts are loaded, with no overwrite.

#### Scenario: receipts order by timestamp

WHEN receipts are appended out of timestamp order
THEN `load_receipts` returns them sorted ascending by timestamp.

#### Scenario: same-timestamp receipts keep append order

WHEN several receipts with the same timestamp are appended one after another
THEN `load_receipts` returns them in append order — the sub-second part of a receipt's identity is compared as a number, never as text.

#### Scenario: save round-trips across reopen

WHEN a status map is saved and a fresh handle over the same location is opened
THEN it loads an equal map.

#### Scenario: shipped backend conforms

WHEN the conformance suite is pointed at `Store`
THEN every check passes.

### Requirement: Stale-run reconciliation

When `af` starts a run or prints status and the pid file
(`<state dir>/af.pid`) names a process that no longer exists, `af` SHALL
treat the previous run as dead: tasks persisted as `running` SHALL be
reconciled before dispatch — each such task is either (a) re-dispatched
through the existing stale-attempt heal path when its retry budget
allows, or (b) marked `failed` with last error `previous run interrupted
(no pid <N>)`. An attempt interrupted by a dead orchestrator SHALL NOT
consume the task's retry budget for the first two interruptions of a
task — through the same ceiling credit a gate-infrastructure failure
earns — and SHALL count from the third on, so a crash loop still reaches
`max_attempts`. Committed work on the interrupted attempt's branch SHALL
be preserved on an archived branch before it is cleared (see the
lifecycle capability). `af status` SHALL additionally print a warning line
`warning: orchestrator pid <N> is dead; <k> task(s) stuck in running`
when it observes a dead pid with `running` tasks. A live pid SHALL
reconcile nothing. Absent or unreadable pid file SHALL keep today's
behavior (self-heal on startup only, no status warning).

#### Scenario: dead pid reconciles running tasks

- GIVEN a state dir whose `af.pid` contains a dead pid and a task persisted as `running`
- WHEN `af run` starts
- THEN the task is re-dispatched (budget allowing) or marked `failed` with the interrupted error, never left in `running`.

#### Scenario: status warns on dead orchestrator

- GIVEN a dead pid file and at least one `running` task
- WHEN `af status` runs
- THEN a warning line naming the pid and the stuck-task count is printed and exit code stays 0.

#### Scenario: live pid reconciles nothing

- GIVEN a live `af run` orchestrator pid
- WHEN another `af run` or `af status` inspects the state
- THEN no task state is changed by reconciliation.

#### Scenario: interrupted attempts spend the budget only twice

- GIVEN `max_attempts = 3` and a task whose running attempt is interrupted by a dead orchestrator three times in a row
- WHEN `af run` reconciles the task each time
- THEN the first two interruptions leave the budget unchanged and the task is re-dispatched; after the third the budget is consumed and the task is marked `failed` with the interrupted error.

### Requirement: Receipt provenance

Every receipt af writes SHALL carry provenance that attributes the attempt
to the orchestrator that ran it, the exact gate run, and the exact git
artifact:

- `receipt_version` — the receipt schema version, `1` for every receipt
  written from this change on. The field SHALL have a serde default of `0`,
  so a receipt written before this change (which lacks the key) loads as
  version `0`.
- `af_version` — the running af's own version string, exactly as
  `af --version` prints it.
- `base_commit` — the merge-target commit the attempt branch was cut from:
  the merge base of the attempt branch and the merge target, taken before
  the attempt is merged. `None` when no attempt branch exists when the
  receipt is written.
- `commit` — the commit on the merge target that brought the attempt's work
  in: the commit `worktree::merge` creates. Set on `merged` receipts and on
  `recovered` bookkeeping receipts; `None` on `failed`, `verified` and
  `interrupted` receipts.
- `gate` — `None` when no gate ran for the attempt; otherwise an object
  with `exit_code` (the gate process's status, `null` when it was killed by
  the timeout), `sha256` (lowercase hex SHA-256 of the gate's combined
  stdout and stderr — the byte stream whose tail a failed receipt's `error`
  carries) and `bytes` (the length of that stream).

Every provenance field SHALL be optional with a serde default, so receipts
written by older af versions remain loadable. Provenance SHALL NOT alter
ledger arithmetic: cost, trust and waste statistics SHALL be computed
exactly as before.

#### Scenario: merged receipt names both commits

WHEN an attempt passes its acceptance gate and is merged
THEN its receipt carries `receipt_version` 1, the running af's `af_version`, a `base_commit` equal to the merge base taken before the merge, a `commit` equal to the merge commit on the merge target, and a `gate` with `exit_code` 0 and the digest of the gate's output.

#### Scenario: gate failure carries the gate proof

WHEN an attempt fails only at the acceptance gate
THEN the failed receipt carries `receipt_version` 1, `af_version` and `base_commit`, a `gate` whose `exit_code` is the gate's non-zero status and whose digest covers the same output whose tail is in `error`, and `commit` `None`.

#### Scenario: attempt without a gate has no gate proof

WHEN a receipt is written for an attempt or bookkeeping outcome for which no gate ran
THEN `gate` is `None`, and `commit` is `None` unless the receipt records a merge.

#### Scenario: legacy receipts stay loadable

WHEN receipts written before this change are read
THEN they load unchanged, read as `receipt_version` 0, and the `af cost` text report over them is byte-identical.

### Requirement: Interrupted attempts carry a heartbeat-bounded duration

The orchestrator SHALL record a heartbeat timestamp on an in-flight attempt
at every poll tick, and an interrupted attempt with a heartbeat SHALL report
its duration as `heartbeat - dispatched_at` (a bounded estimate) instead of
"time since dispatch" (an unbounded upper bound).

#### Scenario: heartbeat present

- **WHEN** an attempt is interrupted and carries a heartbeat_unix
- **THEN** `af cost` reports the interrupted seconds as heartbeat minus dispatch time

#### Scenario: legacy receipt without heartbeat

- **WHEN** an interrupted attempt predates the heartbeat field
- **THEN** the report keeps the today wording (time since dispatch, upper bound)

#### Scenario: heartbeat tracks liveness

- **WHEN** the orchestrator polls an in-flight attempt
- **THEN** the attempt's heartbeat_unix is refreshed on that tick
