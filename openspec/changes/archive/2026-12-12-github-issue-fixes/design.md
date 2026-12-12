# Design: github-issue-fixes

## Boundaries

- One rule runs through the change: **a merge is not an agent verdict.** The
  agent is judged by the gate; the merge is the operator's workspace. A
  workspace problem (dirty tree, wrong branch, untracked collision) must
  cost the task nothing and must be named so the operator can fix it.
- Receipts and the ledger do not change. The only new outcome value reused
  here is the existing `verified` (gate passed, nothing merged).

## Decisions

### D1 — Pin explicitly, fall back to "the branch the attempt was cut from"

`repos.json` keeps the string form (`"<name>": "<path>"`, unpinned) and adds
the object form (`{"path": …, "branch": …}`, pinned). String stays valid so
no existing campaign config breaks; the object is the way to run two
campaigns on one checkout safely. An unpinned attempt is pinned to the
checkout's current branch *when its worktree is cut* and that value is
persisted (`base_branch`), so a restart or a mid-campaign `git checkout`
cannot silently move the merge target. The pinned branch is not checked for
existence at config load (remote-work repositories may not be mounted); a
missing branch fails through the worktree error path, which names it.

Rejected: a global `AF_BASE_BRANCH` — multi-repo campaigns have one base per
repository, and env vars are not in the campaign's evidence pack.

### D2 — Park, do not fail, a blocked merge

The issue asks for a non-retryable failure. A terminal `failed` has no way
back: heal only touches `running` tasks, so the operator would salvage the
branch by hand (`af recover` or a manual merge). The dirty-target pre-flight
already chose the better answer for the same class of problem — *park and
re-check every cycle* — and it is extended here to the merge itself: the
attempt stays in `merge_blocked` with its branch and worktree intact, the
loop retries only the merge, and the moment the checkout is clean and on the
pinned branch the task lands with a normal `merged` receipt. Nothing is spent,
nothing is lost, the stall is visible in the log and `af status`.

Conflicts are different: a re-dispatched agent can rework the change on top
of the moved base, so a conflict (after the single automatic rebase retry)
keeps "failed, retry allowed".

### D3 — The gate decides whether a no-op is success

"NO CHANGE IS NOT SUCCESS" protected against vacuous gates and lazy agents.
It stays true — with one exception: the task's own acceptance gate, run on
the untouched worktree, passes. A gate that requires the task's output
cannot pass on the base by accident, so this is exactly the case the issue
describes (goal already met on the base). The receipt is `verified`, never
`merged`, so the ledger's merge count is not inflated.

### D4 — Check "already landed" before paying for a dispatch

The crash window (#1) is closed by the resume machinery, but a task that
reaches `ready` with its merge already on the base still costs an agent run.
A cheap pre-dispatch check (branch tip is an ancestor of the base, or the
task's own `af: <id> — …` merge commit is in the base history) finishes it
without an agent, gate or receipt.

### D5 — Status warns about the campaign, not about its own display config

`af status` synthesizes a config from run-state when no tasks/workers file
is given; validation warnings about that synthetic object are noise. Only
warnings about the repository/workspace survive.

## Risks

- A parked merge holds a worktree and a DAG edge until the operator acts —
  by design; it replaces a lost attempt with a visible wait.
- `base_branch` is `#[serde(default)]`, so older state files load unchanged.
