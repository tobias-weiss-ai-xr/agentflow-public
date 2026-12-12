# github-issue-fixes — lifecycle delta

## MODIFIED Requirements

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

## ADDED Requirements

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
