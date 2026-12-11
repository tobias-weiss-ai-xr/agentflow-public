# run-hygiene — worktree delta

## ADDED Requirements

### Requirement: Merge-conflict auto-retry

When merging a gate-passing attempt branch into the merge target fails
with a conflict, af SHALL attempt exactly one automatic recovery before
the attempt is judged failed: abort the failed merge in the target
worktree, rebase the attempt branch onto the current merge target head,
and re-run the task's acceptance gate in the rebased worktree. If the
rebase succeeds and the gate passes, the merge is retried and proceeds
as today; if either step fails, the attempt is judged failed with the
original merge error and the attempt branch is archived under
`<prefix>/<id>-rejected-<ts>` as today. The auto-retry SHALL NOT modify
the merge target's content beyond the retried merge itself, SHALL
preserve the attempt's original branch (rebase on a detached copy or
restore the ref on failure), and SHALL emit a receipt phase noting
`merge_retry`.

#### Scenario: trivial conflict recovered

- GIVEN a gate-passing attempt whose merge conflicts because the base moved
- WHEN the rebase onto the target head succeeds and the gate passes
- THEN the merge is retried, the task is `done`, and a `merge_retry` phase is on the receipt.

#### Scenario: non-trivial conflict fails cleanly

- GIVEN a conflicting attempt whose rebase or post-rebase gate fails
- WHEN the auto-retry gives up
- THEN the attempt is judged failed with the original merge error, the original branch is preserved and archived, and the merge target has no leftover merge state.

#### Scenario: at most one retry

- GIVEN an attempt whose retried merge conflicts again
- WHEN the second merge fails
- THEN no further rebase is attempted; the attempt fails as today.
