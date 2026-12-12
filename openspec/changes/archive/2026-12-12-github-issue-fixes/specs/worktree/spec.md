# github-issue-fixes — worktree delta

## MODIFIED Requirements

### Requirement: Merge serialization

Merges into the base branch SHALL be serialized per repository (one in-process lock) so concurrent task merges never race. Only gate-passing tasks SHALL merge. A merge conflict SHALL mark the task failed rather than force-pushing.

Before running `git merge`, af SHALL verify two things about the merge target. First, that it is the attempt's pinned base branch: the checkout's current branch SHALL equal the base branch recorded for the attempt (see "Merge target is pinned per attempt"); otherwise af SHALL NOT run the merge, SHALL NOT touch the working tree, and SHALL return an error naming both branches (`merge target moved: <repo> is on '<current>', this attempt was cut from '<pinned>'; check out '<pinned>' before af merges`). Second, that the target is clean. If the target is dirty, af SHALL NOT run the merge, SHALL NOT modify the operator's working tree (no stash, no checkout, no abort — nothing ran), and SHALL return an error naming the first dirty path (`merge target is dirty (<path>); commit or stash before af merges`). Dirty means `git status --porcelain` is non-empty at the repository path; an unreadable status is treated as dirty (fail safe), never as clean. Neither refusal costs the attempt anything: the gate-passing attempt is parked for a merge retry under its own branch name (see "A blocked merge parks the attempt instead of spending it") and lands once the checkout is clean and back on the pinned branch.

#### Scenario: serialized merges

WHEN multiple tasks pass their gates at the same time
THEN merges happen one at a time and the base branch remains consistent.

#### Scenario: conflict fails task

WHEN a task branch conflicts with the base branch at merge time
THEN the task is marked `failed` (retry allowed), never force-pushed.

#### Scenario: a checkout on another branch never receives the merge

GIVEN a task cut from `main` that passes its gate
AND the repository checkout has since been switched to `feature/x`
WHEN af attempts to merge the task branch
THEN `git merge` is not run, `feature/x` receives no commit, the error names both `feature/x` and `main`, and no attempt is spent.

#### Scenario: dirty merge target never loses the attempt

GIVEN the repository checkout has an uncommitted edit to `notes.txt`
AND a task passes its gate
WHEN af attempts to merge the task branch
THEN `git merge` is not run, the operator's `notes.txt` edit is untouched, an error names `notes.txt`, the task branch keeps its own name, the attempt is parked for a merge retry, and no receipt is written.

## ADDED Requirements

### Requirement: Merge target is pinned per attempt

`af` SHALL determine each attempt's base branch when the attempt's worktree is created — the `branch` pinned for the task's repository in `repos.json` when there is one, otherwise the checkout's current branch at that moment — and SHALL persist it in the task's run-state entry (`base_branch`). Every later merge of that attempt SHALL target exactly that branch, in the same run and after a restart (startup heal reads the persisted value; a legacy entry without it falls back to the checkout's current branch, as before). A pinned branch that does not exist in the repository, or an unpinned checkout on a detached HEAD, SHALL fail the attempt through the worktree error path naming the repository and the branch.

#### Scenario: a pinned repo cuts and merges on the pinned branch

GIVEN `repos.json` pinning `site` to `main`
AND the `site` checkout is on `feature/x`
WHEN a task on `site` runs
THEN its worktree is cut from `main` and its merge targets `main`; the attempt does not start while `site` is on `feature/x`.

#### Scenario: an unpinned repo records the branch it observed

GIVEN a task dispatched while the checkout is on `main`
WHEN the attempt's worktree is created
THEN the run-state entry records `base_branch: "main"`, and the merge after a restart still targets `main`.

#### Scenario: the pin survives a restart

GIVEN a running attempt with persisted `base_branch: "main"`
WHEN `af run` restarts and the attempt resumes
THEN the merge is attempted against `main` and refused, naming both branches, if the checkout is on another branch.

### Requirement: A blocked merge parks the attempt instead of spending it

When a gate-passing attempt cannot be merged for any reason other than a content conflict — a dirty target, a checkout on another branch, git refusing to overwrite untracked files, a hook refusal, any other non-conflict git error — af SHALL NOT judge the attempt failed and SHALL NOT re-dispatch an agent for it. It SHALL journal the phase `merge_blocked`, keep the attempt branch and worktree under their own names (no `rejected-` archive), write no receipt, leave the attempt count unchanged, record `last_error` as `waiting: merge blocked (<reason>)`, log the reason once per distinct reason, and retry ONLY the merge on later loop cycles (no earlier than `retry_delay_s` after the previous try) until it succeeds or the run stops. When the merge finally succeeds the attempt completes exactly as a first-time merge would: the merge is verified, the receipt is `merged` with full provenance, and the branch and worktree are cleaned up. A conflict (after the single automatic retry of "Merge-conflict auto-retry") is NOT a blocked merge and keeps today's outcome: failed, retry allowed. A merge blocked when the run stops resumes as merge-only on startup, like `gate_passed`.

#### Scenario: target dirtied mid-attempt parks instead of failing

GIVEN an attempt whose gate passed
AND the checkout gained an uncommitted edit during the attempt
WHEN af tries to merge
THEN no receipt is written, the attempt count is unchanged, the phase is `merge_blocked`, and the log and `af status` name the dirty path.

#### Scenario: the parked merge lands by itself

GIVEN a parked attempt
WHEN the operator commits the edit
THEN a later cycle merges the branch without an agent or gate run, the receipt is `merged`, and the task is `done`.

#### Scenario: an untracked collision is reported, not retried with an agent

GIVEN the checkout holds untracked files at paths the attempt branch writes
WHEN af tries to merge
THEN git's own message is in `last_error`, the attempt is parked, and the agent is not re-run.

#### Scenario: crash while blocked resumes merge-only

GIVEN persisted phase `merge_blocked` for a stale running task
WHEN `af run` restarts
THEN it retries only the merge — no agent, no gate.
