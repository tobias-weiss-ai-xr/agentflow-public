# director-control-loop — cli delta

## MODIFIED Requirements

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

`af status` SHALL print a human-readable status board whose first line is `state dir: <resolved path>`; `af api status [--json]` SHALL output machine-readable status; `af api results --task <id>` SHALL show gate output and result; `af attach <id>` SHALL tail a running task's live log. The resolved path SHALL be the XDG default when `AF_STATE_DIR` is unset. When the campaign declares a director, `af status` SHALL additionally print one director summary line (consultations used of max, tasks added of max, last consultation reason) and `af api status --json` SHALL carry a `director` object with `rounds_used`, `max_rounds`, `tasks_added`, `max_new_tasks`, `last_reason`, and `journal` (path of `director.jsonl`); without a declared director the JSON output SHALL be unchanged.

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
