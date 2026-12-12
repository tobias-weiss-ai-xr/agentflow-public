# github-issue-fixes — state delta

## MODIFIED Requirements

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
