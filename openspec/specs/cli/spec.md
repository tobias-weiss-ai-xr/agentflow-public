# cli Specification

## Purpose
TBD - created by archiving change rust-orchestrator. Update Purpose after archive.

## Requirements

### Requirement: recover command

`af recover --task <id> [--attempt <n>] [--dry-run]` SHALL re-validate an
archived rejected branch — the copy a rejected attempt leaves under
`<prefix>/<id>-rejected-<attempt>-<ts>` (or the legacy attempt-less
`<prefix>/<id>-rejected-<ts>`, each with an optional `-<n>` collision suffix)
— and merge it into the base branch when it passes, WITHOUT ever re-invoking
the agent. Selection SHALL pick the NEWEST archived branch by PARSING the
numeric `<ts>` (then the `<n>` collision suffix) and never by git output
order or committer dates, so the same branch set always selects the same
branch. When `--attempt <n>` is given, selection SHALL additionally restrict
the candidates to archives whose parsed attempt is exactly `<n>` (a legacy
attempt-less archive parses as attempt `0`, so only `--attempt 0` selects
it); without the flag it SHALL consider every attempt and pick the newest.
`af recover` SHALL never push and SHALL leave the failed attempt's receipt
untouched (history is append-only).

Before any merge, `af recover` SHALL re-validate in this order: (a) SCOPE —
every path the archived branch changes relative to the merge base with the
base branch MUST be covered by the task's CURRENT `scope`, using the same
enforcement helpers and glob matcher the attempt path uses (an empty scope
means any file); (b) GATE — unless the task is `manual`, run the acceptance
gate on the checked-out archived branch exactly as the attempt path does
(including the task's `gate_replay`). The temporary worktree SHALL be removed
on every exit path. On success `af recover` SHALL merge the archived branch
into the base with the message `af: <id> — <title>`, set the task's state to
`Done` with phase `GatePassed`, persist it, remove the recovered worktree and
the archived branch, and print `✓ <id> recovered to done (agent not re-run)`.
It SHALL additionally append a NON-VERDICT `recovered` receipt naming the
archived attempt (see the `state` spec's Recovered receipts requirement),
while leaving the failed attempt's own receipt exactly as it was.

Exit codes: `0` merged (or `--dry-run` reported); `1` re-validation failed
(scope violation or gate failure — the archived branch stays in place); `2`
unknown task, missing `--task ID`, no archived branch to recover, or no
archived branch for the requested `--attempt` (nothing to recover is not a
failure). With `--dry-run`, `af recover` SHALL perform the selection, report
exactly what it would do, and exit `0` without touching anything — no
worktree, no gate run, no merge.

#### Scenario: recover merges an archived branch after revalidating scope and gate

GIVEN task `C` whose `scope` covers `WORK.txt` and whose gate passes when
`WORK.txt` exists, and an archived `tf/C-rejected-<ts>` branch carrying a
committed in-scope change that the gate accepts
WHEN `af recover --task C` runs
THEN it exits 0, the task is `Done` in the state file, the change is in the
base branch, and the archived branch is removed.

#### Scenario: out-of-scope branch fails and survives

GIVEN an archived branch whose change includes a file the task's CURRENT
scope does not cover
WHEN `af recover --task <id>` runs
THEN it exits 1, prints the out-of-scope file, and the archived branch
survives (no merge, no worktree left behind).

#### Scenario: gate-failing branch fails and survives

GIVEN an archived branch whose checked-out content fails the task's acceptance gate
WHEN `af recover --task <id>` runs
THEN it exits 1 and the archived branch survives (no merge, no worktree left behind).

#### Scenario: dry run reports without changing anything

GIVEN an archived branch for a task
WHEN `af recover --task <id> --dry-run` runs
THEN it exits 0, names the branch it would recover, and changes nothing
(no worktree, no gate run, no merge; the archived branch survives and the
task state is untouched).

#### Scenario: attempt flag selects the archived attempt

GIVEN a task with archived branches for several attempts
WHEN `af recover --task <id> --attempt <n>` runs
THEN it recovers the newest archive whose name parses to attempt `<n>` (not
the newest archive overall), merging that attempt's work.

#### Scenario: attempt flag rejects an unknown attempt

GIVEN a task with no archived branch for attempt `<n>`
WHEN `af recover --task <id> --attempt <n>` runs
THEN it exits 2 naming the attempt searched and changes nothing.

#### Scenario: no attempt flag picks the newest archive

GIVEN a task with archived branches for several attempts, all recoverable
WHEN `af recover --task <id>` runs without `--attempt`
THEN it recovers the archive with the greatest parsed `<ts>` regardless of
which attempt it names.

#### Scenario: unknown task exits two

WHEN `af recover --task <unknown-id>` runs
THEN it exits 2 with `config error: unknown task '<unknown-id>'`.

#### Scenario: no archived branch exits two

GIVEN a task with no archived rejected branch
WHEN `af recover --task <id>` runs
THEN it exits 2 naming the `<prefix>/<id>-rejected-<ts>` pattern searched
(nothing to recover is not a failure).

### Requirement: Run commands

`af run` SHALL run the dispatch loop until all tasks are done or deadlock, honoring `--once` (one dispatch round), `--dry-run` (show plan, change nothing), `--worker <name>`, `--task <id>`, and `--poll <secs>`. Before dispatching a worker for a ready task, `af run` SHALL look for an archived rejected branch for that task and, when the branch's change is covered by the task's CURRENT `scope` and the task's CURRENT acceptance gate passes on it, merge it and mark the task `Done` WITHOUT invoking the agent (the pre-dispatch reuse required by `lifecycle`), printing a line naming the reused branch. A successful reuse SHALL additionally append the same NON-VERDICT `recovered` receipt `af recover` writes, naming the archived attempt. This reuse is ON by default; setting `AF_NO_REUSE=1` disables it for a clean re-run. Reuse never fires for a task with no archive, an out-of-scope archive, a gate-failing archive, or a task already `Done`; those cases fall through to the normal agent dispatch. `af run` SHALL additionally accept `--no-director`, which disables every director consultation for that run while leaving the campaign goal's done gate and exit-code contract in force. When the campaign declares a `goal.done` gate, `af run` SHALL exit `0` only when that gate passes after all in-scope tasks are done, and SHALL exit `4` when the gate fails and no director action remains; the existing exit codes `2` (deadlock) and `3` (budget) keep their meaning, with `2` reported only after a declared director had its consultation. `af run --dry-run` on a campaign with a director SHALL print the decision points at which the director would be consulted and SHALL NOT contact the director worker.

#### Scenario: dry run changes nothing

WHEN `af run --dry-run` runs against a config with pending tasks
THEN it prints the dispatch plan, creates no worktrees, and exits 0.

#### Scenario: full run completes

WHEN `af run` runs against a config whose tasks all pass
THEN all tasks reach `done` and the process exits 0.

#### Scenario: pre-dispatch reuse never re-pays for archived work

GIVEN a ready task with an archived rejected branch whose change the task's
CURRENT `scope` covers and whose CURRENT gate passes on it
WHEN `af run` dispatches the task
THEN it reuses the archive (merge, `done`, archived branch deleted) without
invoking the agent, while `AF_NO_REUSE=1` disables that reuse.

#### Scenario: no-director keeps the goal contract

GIVEN a campaign declaring a goal and a director whose done gate fails
WHEN `af run --no-director` runs
THEN no director consultation occurs and the process exits 4.

#### Scenario: dry run never contacts the director

GIVEN a campaign declaring a director
WHEN `af run --dry-run` runs
THEN the output names the director and the decision points, and the director worker is not invoked.

### Requirement: Status and inspection commands

`af status` SHALL print a human-readable status board whose first line is `state dir: <resolved path>`; `af api status [--json]` SHALL output machine-readable status; `af api results --task <id>` SHALL show gate output and result; `af attach <id>` SHALL tail a running task's live log. The resolved path SHALL be the XDG default when `AF_STATE_DIR` is unset. The board SHALL tag a task whose latest failure is infrastructure-class with `[infra]` on its line (the class of its `last_error`, through the same shared classifier the receipts use), so the operator can tell a broken host from a rejected attempt without `--json`. When the campaign declares a director, `af status` SHALL additionally print one director summary line (consultations used of max, tasks added of max, last consultation reason) and `af api status --json` SHALL carry a `director` object with `rounds_used`, `max_rounds`, `tasks_added`, `max_new_tasks`, `last_reason`, and `journal` (path of `director.jsonl`); without a declared director the JSON output SHALL be unchanged. When `af status` is run without a tasks or workers file and synthesizes its display config from run-state, it SHALL NOT print validation warnings about that synthetic config (a missing acceptance gate or cost basis on the synthetic `_status` worker is not a campaign defect); warnings about the repository or the workspace SHALL still print.

#### Scenario: json status

WHEN `af api status --json` runs
THEN valid JSON with every task's state is printed to stdout.

#### Scenario: attach tails log

WHEN a task is running and `af attach <id>` runs
THEN it streams that task's log lines until the task finishes.

#### Scenario: status names the XDG state dir

GIVEN `AF_STATE_DIR` unset and `XDG_STATE_HOME` set to a temp dir
WHEN `af status` prints the human board
THEN the first line is `state dir: <tmp>/agentflow/<repo-basename>`.

#### Scenario: director summary appears only when declared

GIVEN a campaign with a director that has been consulted twice
WHEN `af api status --json` runs
THEN the `director` object reports `rounds_used: 2` and the journal path, while a campaign without a director has no `director` key.
#### Scenario: status without a campaign config prints no synthetic warnings

GIVEN a state dir with a run-state naming one task
AND no tasks.json / workers.json is supplied to `af status`
WHEN `af status` prints the board
THEN the task's state is printed and no line mentions `no acceptance gate` or `no cost basis`.

#### Scenario: board tags infrastructure failures

GIVEN a task whose `last_error` is an infrastructure-class reason (for example a gate that could not run: `No space left on device`)
WHEN `af status` prints the board
THEN that task's line carries `[infra]`, while a task whose last error is a gate verdict on the work carries no tag.

### Requirement: Cost report

`af cost` SHALL append a per-worker trust section: worker name, wins/total,
trust rate (wins ÷ attempts, two decimals), and MEAN_S — the mean
wall-clock seconds over the worker's VERDICT attempts, ONE decimal, `-`
when the worker has no verdict attempt — all computed from receipt
outcomes that are VERDICTS on the worker: `interrupted` receipts are
excluded from the numerator, the denominator, and the mean, because they
carry no agent or gate result and their duration is a placeholder, not a
measurement. MEAN_S is the same statistic the router reads as its last
tie-break, so the routing choice is inspectable from the report. `af cost` SHALL also report wasted spend — the total
wall-clock seconds and the attempt count of attempts whose outcome was not
`merged`, the wasted percentage of all selected attempts, and a breakdown
grouped by failure CAUSE (the text before the first `:` in the receipt's
`error`, trimmed, with runs of whitespace collapsed) — computed over the
SAME receipt selection as the rest of the report, so `--last`, `--since`,
and `--task` narrow the waste figures too. `af cost` SHALL additionally
report interrupted attempts distinctly, as their own `INTERRUPTED` outcome
line naming the attempt count, since their duration is unknown (recorded as
0.0s) — while keeping them out of the trust denominator. The table SHALL
include a TOKENS column summing the `tokens` recorded on the selected
receipts, showing `-` when none are recorded, and the report SHALL name
every unreadable receipt file (one warning line per file) without failing.

`af cost` SHALL also estimate EXPENSE, so a campaign whose providers report
no price can still see who is burning the budget. ONE basis line SHALL be
printed above the tables stating the basis in force: `declared prices
(USD per 1M tokens)` when any worker declares `price_per_mtok_usd` (with a
note when some workers declare only `params_b`), `params_b proxy (relative;
cheapest declared worker = 1.00x)` when any declares `params_b` and none a
price, or `none` otherwise — so a relative proxy can never be misread as
money. Both tables SHALL carry a COST column (immediately after TOKENS in
the task table, immediately after MEAN_S in the worker table): `$<usd>`
with four decimals from a declared price (real money, via the cost model's
`estimate_usd`), `N.NNx` with two decimals from the `params_b` proxy (the
rate relative to the cheapest declared `params_b` — never a `$`), or `-`
when the worker declares neither basis, is absent from the config, or the
receipts carry no tokens. A task row spanning several attempts SHALL sum
the dollars when every attempt is priced, use the token-weighted mean ratio
when every attempt is sized, and show `-` otherwise. Receipts naming a
worker absent from `cfg.workers` SHALL render as `-` and be listed in ONE
footnote line after the tables (attempt count plus the sorted, deduplicated
names) — a note, never an error, never blocking the report.

A receipt carrying the provider's OWN reported cost (`cost_micros`, integer
micro-USD) is a MEASUREMENT of real money and SHALL outrank every declared
basis for the attempt it belongs to — even on a worker that also declares a
price, and even on one declaring nothing. On a report where any selected
receipt carries a measured cost, both tables' COST cells SHALL be folded
attempt-by-attempt through that truthfulness ladder (measured dollars,
then price-estimated dollars, then the `params_b` ratio, else unknown),
keeping round 10's row invariants exactly: a row is in DOLLARS only when
every attempt in it can be expressed in dollars (measured or estimated) —
a measured dollar amount and a parameter RATIO are incommensurable, so a
measured+sized row stays `-` just as a price+sized row does — and a row is
a RATIO only when every attempt is sized. A dollars figure containing ANY
estimated term SHALL be marked `~` (for example `~$0.0123`) so an
assumption is never presented as a measurement, while a row of purely
measured costs carries no `~`; `-` still means unknown, never free. On
such a report the basis line SHALL name the measured source —
`cost basis: provider-reported (USD)` — appending how many of the selected
attempts were estimated from a declared price (for example `; 1 of 2
attempt(s) estimated from a declared price`). A report none of whose
selected receipts carries a measured cost SHALL keep the declared-basis
lines byte-for-byte.

#### Scenario: trust section lists each worker with history

GIVEN receipts exist for workers w1 (2 merged, 1 failed) and w2 (1 merged)
WHEN `af cost` runs
THEN the trust section shows `w1 2/3 0.67` and `w2 1/1 1.00`.

#### Scenario: wasted spend surfaces failed attempts

GIVEN receipts where 2 of 4 attempts failed (100.0s on one failure reason, 20.0s on another)
WHEN `af cost` runs
THEN the report shows the waste total `WASTED: 120.0s on 2 of 4 attempt(s) (50.0%)` and a by-reason breakdown naming each failure reason with its seconds, and `--last` narrows the waste figures to the same selected receipts.

#### Scenario: unreadable receipts are reported by the cost report

GIVEN the receipt directory holds valid receipts and one truncated `*.json` receipt
WHEN `af cost` runs
THEN the report names the truncated file and still reports the valid receipts' spend.

#### Scenario: wasted reasons group by cause not by file list

GIVEN two failed receipts whose `error` values share the text before the first `:` but list different files after it
WHEN `af cost` runs
THEN the breakdown shows ONE row for that cause whose seconds are the sum and whose count is both failures, with a key that is not truncated mid-word.

#### Scenario: cost report shows tokens when present

GIVEN receipts whose `tokens` are recorded and receipts whose `tokens` are absent
WHEN `af cost` runs
THEN the TOKENS column shows the summed tokens for the recorded receipts and `-` for the ones with no tokens.

#### Scenario: interrupted attempts are reported distinctly

GIVEN a receipt whose `outcome` is `interrupted` (an attempt lost when the orchestrator was killed mid-attempt)
WHEN `af cost` runs
THEN the report shows a distinct `INTERRUPTED` line for it and its worker's `WINS/TOTAL` is unchanged by it.

#### Scenario: Cost report shows relative expense when no provider reports a price

GIVEN two workers declaring different `params_b` (8 and 40) and receipts carrying `tokens`, one of which has no `tokens`
WHEN `af cost` runs
THEN one basis line above the tables says `cost basis: params_b proxy (relative; cheapest declared worker = 1.00x)`, the cheapest declaring worker shows `1.00x`, the bigger one shows its real ratio (`5.00x`), and the attempt whose receipt has no tokens shows `-` — and no `$` appears anywhere.

#### Scenario: A declared price is reported as dollars

GIVEN a worker declaring `price_per_mtok_usd` (and also `params_b`) with a receipt carrying `tokens`
WHEN `af cost` runs
THEN its COST cell shows `$<usd>` computed from its tokens with four decimals and never an `x` ratio, and the basis line says `declared prices` (noting any workers that declare only `params_b`).

#### Scenario: The cost report prefers a measured cost over a declared one

GIVEN a receipt carrying a provider-reported `cost_micros` on a worker that ALSO declares `price_per_mtok_usd`, a task row mixing that measured attempt with an estimated-priced attempt, and a task row mixing a measured attempt with a `params_b`-only attempt
WHEN `af cost` runs
THEN the measured attempt's COST cell shows its measured dollars with NO `~` (not the figure its declared price would estimate), the mixed measured+estimated row shows the summed dollars marked `~`, the measured+sized row stays `-`, and the basis line says `cost basis: provider-reported (USD)` naming how many attempts were estimated from a declared price.

#### Scenario: The cost report shows the duration the router reads

GIVEN receipts where worker w1 has verdict attempts of 2.0s and 6.0s plus one `interrupted` attempt of 999s, and worker w2 has one verdict attempt of 3.0s
WHEN `af cost` runs
THEN the worker table shows a MEAN_S column with `4.0` for w1 and `3.0` for w2 — the `interrupted` attempt is excluded from the mean exactly as it is from wins/total, and stays visible on its own INTERRUPTED line.

#### Scenario: Receipts naming a worker absent from the config are footnoted

GIVEN receipts naming workers that are not in `cfg.workers` alongside receipts for a configured worker
WHEN `af cost` runs
THEN it exits 0, shows `-` for the absent workers' rows, and prints one footnote line after the tables listing the absent names (sorted, deduplicated) with the attempt count.

#### Scenario: A declared basis is never blank

GIVEN workers that declare `params_b` or `price_per_mtok_usd` whose receipts record no `tokens` at all (the default output mode captures none)
WHEN `af cost` runs
THEN each declaring worker's COST cell still shows its declared rate — `N.NNx` relative to the cheapest declaring worker, or `$<price>/Mtok` for a declared price, unit-suffixed so a rate is never misread as a spend — because a declared rate is a property of the worker and not of the tokens that happened to be recorded; only a worker declaring neither basis shows `-`.

#### Scenario: The interrupted placeholder is not a missing worker

GIVEN an `interrupted` receipt whose `worker` is the placeholder `unknown` (the startup heal cannot know which worker a killed attempt was running)
WHEN `af cost` runs
THEN the report shows the `INTERRUPTED` line for that attempt but does NOT footnote `unknown` as a worker absent from the config, while a receipt naming a worker that genuinely is not in `cfg.workers` is still footnoted.

### Requirement: Recovered spend in the cost report

`af cost` SHALL report recovered attempts on their own `RECOVERED:` outcome
line, distinct from `WASTED` and `INTERRUPTED` — recovery merged work that was
already paid for, so it is neither a new attempt nor lost spend. A failed
receipt paired by (task, attempt) with a `recovered` receipt in the SAME
receipt selection SHALL leave the wasted total, the wasted attempt count and
the `WASTED BY REASON` breakdown, and its wall-clock SHALL be reported as
reclaimed on the `RECOVERED` line. The wasted percentage denominator SHALL
count only real attempts: `recovered` markers (0.0s, no agent ran, not an
attempt) SHALL be excluded from it, while the failed receipt they pair with
stays counted as one attempt whether or not it was later recovered.

#### Scenario: Recovered failures leave the wasted total

GIVEN a failed receipt of 100.0s and a `recovered` receipt for the same task and attempt in the selection
WHEN `af cost` runs
THEN the `RECOVERED` line names 1 attempt and 100.0s reclaimed, and the `WASTED` line counts neither that failure nor its seconds.

#### Scenario: Only the paired failure is reclaimed

GIVEN two failed receipts for different attempts of a task, only one paired with a `recovered` receipt
WHEN `af cost` runs
THEN only the paired failure leaves `WASTED` and the `WASTED BY REASON` breakdown; the unpaired failure stays wasted.

### Requirement: Worker infra-drift breakdown in the cost report

`af cost` SHALL show, for each worker in its per-worker table, the infra-failure count for that worker: the number of SELECTED failed receipts whose `failure_class` is `"infra"` (provider 4xx/5xx, rate limit, transport/harness timeout, dead model name). It SHALL render as an `INFRA` column immediately after `MEAN_S`, showing `0`-hidden as `-`, and SHALL NOT alter the verdict-derived `WINS/TOTAL` or trust rate (infra failures stay outside the verdict numerator and denominator). When any worker in the selection has `infra > 0`, `af cost` SHALL append a footnote line naming, per affected worker, the count and the most recent such receipt's `error` (capped 200 chars, one per worker, sorted by worker name, no truncation mid-word); when no selected receipt is infra, the report SHALL be byte-identical to today (no `INFRA` column content and no footnote). The column and footnote SHALL narrow with the same selection as the rest of the report (`--last`, `--since`, `--task`), so a worker's drift over a specific window is visible next to its trust.

#### Scenario: infra failures surface per worker

GIVEN receipts where worker w1 has 3 infra-class failed receipts (dead model 400s) and 2 merged verdicts, and worker w2 has only clean verdicts
WHEN `af cost` runs
THEN the worker table shows `w1` with `2/2` wins/total (`INFRA` = 3) and `w2` with `INFRA` `-`, and a footnote names w1's count and its most recent infra error; `--last` narrows both to the selected receipts.

#### Scenario: an all-healthy report is unchanged

GIVEN receipts where no selected failure is infra-class
WHEN `af cost` runs
THEN no `INFRA` column content and no infra footnote appear (the report matches the pre-change output byte-for-byte).

#### Scenario: worker absence from the config stays a note, not a column

GIVEN a selected infra receipt naming a worker absent from `cfg.workers`
WHEN `af cost` runs
THEN the existing "absent from the config" footnote still names that worker, and the infra breakdown does not invent trust rows for it.

### Requirement: Campaign commands

`af` SHALL provide a `campaign` subcommand family: `af campaign new <name> [--repos <path>]`, `af campaign ls [--json]`, `af campaign rm <name> [--force]`, and `af campaign migrate <path> [--name <name>]`. Each SHALL exit `0` on success and non-zero with a single-line error naming the reason on failure, and SHALL perform no partial writes on failure (the campaign home is created atomically via a temp dir and rename).

#### Scenario: new is atomic on failure

GIVEN a campaign home `demo` already exists
WHEN `af campaign new demo` runs
THEN the command exits non-zero and no temp directory is left behind under the campaigns root.

#### Scenario: ls human output

GIVEN campaign homes `a` (2 tasks) and `b` (5 tasks)
WHEN `af campaign ls` runs
THEN two lines are printed, each naming the campaign, its task count, and a last-activity timestamp.

### Requirement: Decision report

`af decisions` SHALL print the decision journal (`<state dir>/decisions.jsonl`)
as a report per checkpoint and question: the number of answers, the band
histogram (apply / escalate / defer), the distribution of top answers, the
mean top probability, the error count, and — where a ground truth exists —
the realized outcome: for triage actions `retry` and `escalate_cascade`, the
share of next attempts that passed their gate; for `give_up`, nothing (no
later attempt exists by construction). The report SHALL mark an uncalibrated
decide worker (`calibrated` false on any record) with a visible warning. With
no journal the command SHALL say so and exit `0`.

#### Scenario: report with no decisions

WHEN `af decisions` runs in a state dir without `decisions.jsonl`
THEN it prints that no decisions were recorded and exits `0`.

#### Scenario: report summarizes bands and outcomes

WHEN the journal holds triage records in every band, one of which re-armed a task whose next attempt merged
THEN `af decisions` prints per-question counts, the band histogram, the mean top probability, and the realized next-attempt pass share for the re-armed tasks.

#### Scenario: uncalibrated decide worker is flagged

WHEN any record carries `calibrated` false
THEN `af decisions` prints a visible warning saying the probabilities are not calibrated.

### Requirement: af clean --all sweeps finished campaign state dirs

`af clean [--dry-run]` SHALL keep its current behavior (orphan worktrees
and archived rejected branches of the current state dir) and SHALL
additionally: when `--all` is passed, sweep campaign state directories
under the campaign home that hold no live orchestrator pid and whose
tasks are all in a terminal state (`done`/`failed`), moving each such
directory into `<campaign home>/trash/`; and when a swept directory
contains worktrees with uncommitted changes, copy those files to
`<campaign home>/trash/salvage/<dir>/<relpath>/` before removal. State
directories with a live pid or non-terminal tasks SHALL never be swept.
`/tmp/<campaign>-launch.pid` files naming dead processes SHALL be
removed by the same sweep.

#### Scenario: clean --all sweeps finished campaigns

- GIVEN two campaign state dirs, one all-done and one with a task `running`
- WHEN `af clean --all` runs
- THEN the all-done dir is moved to trash and the running one is left untouched.

#### Scenario: dirty worktree is salvaged

- GIVEN a swept campaign whose worktree holds an uncommitted file
- WHEN `af clean --all` runs
- THEN the file exists under `trash/salvage/...` afterwards.

#### Scenario: dry-run changes nothing

- WHEN `af clean --all --dry-run` runs
- THEN only a report is printed and no directory or file is moved.

### Requirement: Cost ledger export

`af cost --export PATH` SHALL write the receipts selected by the existing
`--task`, `--last` and `--since` filters as JSON Lines — exactly one
complete JSON object per line, no pretty-printing, in ledger order — and
SHALL NOT print the text report. `PATH` `-` SHALL write the records to
standard output; any other `PATH` SHALL be replaced atomically (a temp file
in the same directory, then rename). The command SHALL exit 0 and print the
one-line summary `exported <N> receipts to <PATH>` — on standard error when
`PATH` is `-`, on standard output otherwise. Unreadable (torn) receipts
SHALL be reported exactly as the text report reports them (`warning:` lines)
and SHALL NOT block the export of the readable history.

Each line SHALL be an export record of schema version 1 with this key set,
in this order:

`schema_version`, `task`, `attempt`, `ts`, `outcome`, `worker`, `model`,
`failure_class`, `wall_clock_s`, `turns`, `tokens`, `prompt_tokens`,
`completion_tokens`, `cost_micros`, `cost_est_micros`, `cost_basis`,
`contracts`, `error`, `receipt_version`, `af_version`, `base_commit`,
`commit`, `gate`.

- `schema_version` is the integer `1`.
- Receipt fields are copied under their receipt names; an absent or `None`
  value is JSON `null`; a receipt lacking `receipt_version` exports `0`.
  `contracts` is the receipt's array or `null`; `gate` is the receipt's
  object or `null`.
- `cost_basis` is `"measured"` when the receipt carries `cost_micros`;
  otherwise `"estimated"` when the ledger's own estimate for the attempt
  (the worker's declared basis applied by `cost::attempt_expense`) yields a
  MICRO-USD figure; otherwise `null`. `cost_est_micros` is that figure:
  equal to `cost_micros` when measured, the estimate when estimated,
  `null` otherwise. A worker absent from the loaded workers config
  contributes no estimate — never a guess.

The schema SHALL be stable: v1 keys are never renamed or removed, new keys
may only be appended, consumers MUST ignore unknown keys, and an
incompatible change SHALL bump `schema_version`. The export SHALL be
deterministic: the same receipts and config produce byte-identical output
(no timestamps, no environment data).

#### Scenario: export writes one JSON object per line

WHEN the ledger holds receipts for several tasks and `af cost --export out.jsonl` runs
THEN `out.jsonl` has exactly one line per receipt, each line parses as one JSON object with the v1 key set in order and `schema_version` 1, and the summary line reports the count.

#### Scenario: export honors the cost filters

WHEN `af cost --export out.jsonl --task ID` runs
THEN `out.jsonl` holds exactly the receipts the text report would select for the same filter — the same ledger selection, in the same order.

#### Scenario: dash writes the records to standard output

WHEN `af cost --export -` runs
THEN the records go to standard output with nothing else on it, and the summary line goes to standard error.

#### Scenario: export is deterministic

WHEN the same ledger is exported twice
THEN the two outputs are byte-identical.

#### Scenario: torn receipts warn but do not block

WHEN a receipt file is unreadable
THEN the export prints the same `warning:` line as the text report, writes every readable receipt, and exits 0.

### Requirement: Evidence pack

`af evidence --task ID [--out PATH]` SHALL emit exactly one JSON document —
the evidence pack of that task — to standard output, or, with `--out`, to
`PATH`, replaced atomically. An unknown task id SHALL produce a non-zero
exit status, a one-line error on standard error naming the id, and nothing
on standard output.

The pack SHALL have schema version 1 with this key set, in this order:

`schema_version`, `task`, `receipts`, `journal`, `git`.

- `schema_version` is the integer `1`.
- `task` copies the task's declaration from the loaded tasks config: `id`,
  `title`, `deps`, `scope`, `accept`, `repo` (values verbatim).
- `receipts` holds every export-schema-v1 record of the task's receipts, in
  ledger order.
- `journal.decisions` holds every record of `decisions.jsonl` whose `task`
  equals the id, verbatim, in file order; `journal.director` holds every
  record of `director.jsonl` whose `tasks` map contains the id, verbatim, in
  file order. A missing journal file yields an empty array.
- `git` is `null` when the task has no receipt carrying a `commit`, or when
  the diff cannot be computed; otherwise an object with `base_commit`,
  `commit` (from the newest merged or recovered receipt) and `diffstat` —
  the standard output of `git diff --stat <base_commit>..<commit>` run in
  the task's repo. `base_commit` is `null` when the receipt carries none,
  in which case `diffstat` is `null` as well.

A missing or unreadable source SHALL degrade to an empty part of the pack,
never to an error: the pack is evidence of what exists.

#### Scenario: pack joins declaration, receipts, journal and git

WHEN a merged task has receipts, a decision journal record naming it, a director journal record listing it, and a merge commit
THEN the pack carries its declaration, its receipts as v1 records, exactly those two journal records under `journal`, and a `git` object whose `diffstat` is the diff of `base_commit..commit`.

#### Scenario: pack of an unmerged task has no git facts

WHEN the task's receipts carry no `commit`
THEN `git` is `null` and the receipts and journal parts are still present.

#### Scenario: unknown task exits non-zero

WHEN `af evidence --task nope` runs for an id that is not in the tasks config
THEN the command exits non-zero, prints one line naming the id on standard error, and prints nothing on standard output.

#### Scenario: out writes atomically

WHEN `af evidence --task ID --out pack.json` runs
THEN `pack.json` parses as one JSON document and no temporary file is left behind in its directory.

### Requirement: Help for every subcommand

`af <subcommand> --help` and `af <subcommand> -h` SHALL print the usage text
and exit `0`, exactly as bare `af --help` does, without loading a tasks or
workers file, printing validation warnings, or touching run state. The
subcommand name SHALL be validated first: an unknown subcommand keeps
today's error even when `--help` follows it.

#### Scenario: subcommand help exits zero without a config

GIVEN no tasks.json and no workers.json in the working directory
WHEN `af run --help` runs
THEN the usage text is printed, the exit status is 0, and stderr is empty.

#### Scenario: unknown subcommand help is still an error

WHEN `af bogus --help` runs
THEN the exit status is non-zero and the error names `bogus`.
