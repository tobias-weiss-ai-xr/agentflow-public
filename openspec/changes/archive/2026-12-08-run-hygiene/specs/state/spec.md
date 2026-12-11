# run-hygiene — state delta

## ADDED Requirements

### Requirement: Stale-run reconciliation

When `af` starts a run or prints status and the pid file
(`<state dir>/af.pid`) names a process that no longer exists, `af` SHALL
treat the previous run as dead: tasks persisted as `running` SHALL be
reconciled before dispatch — each such task is either (a) re-dispatched
through the existing stale-attempt heal path when its retry budget
allows, or (b) marked `failed` with last error `previous run interrupted
(no pid <N>)`. `af status` SHALL additionally print a warning line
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
