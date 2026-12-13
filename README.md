# agentflow

**Parallel LLM task execution on isolated git worktrees.**

<p align="center">
  <img src="docs/diagrams/hero.svg" alt="agentflow: tasks.json and workers.json declare N tasks and M providers; each task runs in a fresh git worktree, is dispatched to an agent CLI by UCB1 trust routing, verified against an acceptance gate, then merged or archived; every attempt writes a receipt that feeds the cost and trust ledger" width="100%">
</p>

agentflow is a small Rust orchestrator that dispatches declarative tasks to
multiple LLM providers in parallel (via an OpenAI-compatible **agent CLI**),
each running in an isolated git worktree. Tasks are verified against exact
acceptance gates before being merged to the base branch.

```mermaid
flowchart LR
    T["tasks.json<br/>N declarative tasks"] --> AF
    W["workers.json<br/>M providers"] --> AF
    E["env (AF_*)"] --> AF

    AF["af run"] --> WT["Prepare<br/>fresh worktree + branch"]
    WT --> A["Dispatch<br/>agent CLI · UCB1 routing"]
    A --> G{"Verify<br/>accept gate"}
    G -->|exit 0| M["Merge<br/>to base branch"]
    G -->|fail · stall · timeout<br/>scope · conflict| AR["Archive<br/>branch-rejected-ts"]
    M --> RC["receipt<br/>outcome · wall-clock · cost"]
    AR --> RC
    RC -->|Learn| UCB["trust + cost ledger<br/>→ next dispatch"]
    UCB -.->|routes| A
```

The orchestrator stays thin (ADR-1): it drives `git` and an OpenAI-compatible
agent CLI (`pi`, opencode, …) as subprocesses. It never talks to LLM
providers directly.

## How it works

`af run` runs a **campaign**: it reads a declarative task list and drives the
agent CLI to completion per task — one worker per provider+model slot, each
task in its own throwaway git worktree:

1. **Prepare** — for every ready task, `af` creates a fresh worktree and
   branch off the current base. Tasks whose `scope` globs overlap are never
   dispatched at the same time.
2. **Dispatch** — each task's prompt goes to a free worker, chosen by UCB1
   trust routing. A failed attempt retries up to `max_attempts`, and the
   retry prompt lists the earlier failures so the agent doesn't repeat them.
3. **Verify** — the task's `accept` command must exit `0` inside the
   worktree. Until it does, the branch is never merged.
4. **Merge** — a passing gate merges the branch to the base; the outcome is
   recorded in a receipt. Every other ending — stall, timeout, scope
   violation, merge conflict, interruption — archives the branch as
   `<branch>-rejected-<ts>` instead of destroying paid-for work.
5. **Learn** — receipts drive the `af cost` ledger (spend, waste, per-worker
   trust) and the router, so routing and budget reports improve across
   campaigns.

Tasks, workers, and repos are plain JSON — full references in the
[Task schema](#task-schema-configtasksjson) and
[Worker schema](#worker-schema-configworkersjson) sections below.

## Contents

- [How it works](#how-it-works)
- [Features](#features)
- [Quick start](#quick-start)
  - [Environment variables (`AF_*`)](#environment-variables-af_)
  - [Docker / Nix](#docker--nix)
- [Versioning & releases](#versioning--releases)
- [CLI](#cli)
- [Goal-directed campaigns (director)](#goal-directed-campaigns-director)
- [Decision layer (triage + pre-screen)](#decision-layer)
- [Campaign monitoring](#campaign-monitoring)
- [Task schema](#task-schema-configtasksjson)
- [Worker schema](#worker-schema-configworkersjson)
- [Sandboxing](#sandboxing)
- [Agent CLI compatibility](#agent-cli-compatibility)
- [Dogfooding / parallel workers](#dogfooding--parallel-workers)
- [Testing](#testing)
- [Coverage ratchet](#coverage-ratchet)
- [License](#license)

## Features

- **Parallel dispatch** — one worker per provider+model slot; concurrent tasks in isolated git worktrees
- **Multi-repo** — one campaign can touch several repositories: `repos.json` maps names to paths, each task's worktree/branch/merge targets its own repo, deps order across repos
- **Measured routing** — every attempt leaves a receipt with its outcome; free workers are picked by UCB1 (track record + exploration), per-worker trust shown in `af cost`; ties among equally trusted workers go to the cheaper declared basis, then to the faster measured mean, and only then to config order
- **Evidence** — receipts are attributable (`receipt_version`, the running `af --version` string, the `base_commit` the attempt branch was cut from, the merge `commit`) and carry the gate proof (exit status plus SHA-256 and byte length of the gate's output), and they export: `af cost --export PATH` (schema-v1 JSON Lines, one object per receipt) and `af evidence --task ID` (one JSON pack: declaration, receipts, journal records, git facts of the merge)
- **Retry memory** — failed attempts record their error; retry prompts list the task's earlier failures so the agent doesn't repeat them
- **Exact acceptance gates** — each task declares a shell command that must exit 0 before merge
- **Verification tasks** — `verify: true` makes the gate the sole deliverable: the branch is archived (never merged) and the receipt records `verified`; an optional `accept_report.json` of per-contract verdicts is parsed best-effort and surfaced in `status --json` and retry prompts. A merged task's gate may write the same report, and its verdicts ride the merged receipt's `contracts` field the same way (a merge is a success, so there is no retry prompt to seed)
- **Honest success** — `Merged` means the base really contains the work, and it is never inferred from an exit code: if the agent exits 0 leaving a dirty worktree the harness commits that tree before judging it (so the scope check, the gate and the merge all see the same content), an attempt that ends with zero commits ahead of the base is a failure rather than a silent `Done`, and the merge is verified against the base before it is reported
- **Work preserved on every failure path — and resumed** — a stall, a timeout, a non-zero agent exit, a scope violation, a merge conflict or an interrupted campaign all archive the attempt's branch as `<branch>-rejected-[<attempt>-]<ts>`; `af recover`, or the next `af run`, can then land that work without paying an agent for it twice. A turn-cap continuation and a healed interrupted attempt are cut AT that archive when the task's current scope covers it, so the paid commits are in the worktree instead of being re-derived, and the retry prompt says whether the work is already present or has to be restored
- **Infrastructure is not a verdict** — a gate that could not evaluate the work (a full filesystem, a gate binary that could not start, the accept timeout) is recorded `infra`, keeps its archive salvageable and raises the task's attempt ceiling by one (at most two per task), while a gate that ran and rejected the work stays a verdict whatever it printed. The status board tags the former `[infra]`
- **Dependency DAG** — `deps` ordering, critical-path priority, deadlock detection
- **Goal-directed campaigns** — a top-level `goal` adds a `done` gate (exit `0` only when it passes, `4` when the board is green but the goal is not) and an optional **director**: an advisory worker consulted only at decision points (deadlock, exhausted retries, unmet goal, budget quarters, periodic checks) whose typed actions — validated, journaled, budgeted — can only edit the task list, never a verdict
- **Contention avoidance** — tasks with overlapping `scope` globs are not dispatched concurrently
- **Retry** — `max_attempts` per task, fresh branch + worktree on every attempt
- **Self-healing** — atomic JSON state; crash-safe resume; orphan worktree cleanup at startup, plus `af clean [--dry-run]` to sweep leftovers from crashed runs — including the archived `<branch>-rejected-*` refs, whose branches are kept while their task is still running
- **Validated config** — `af validate` pre-flights tasks/workers (dependency cycles, duplicate ids, no enabled workers) without dispatching anything
- **Observable** — status board (`af status [--json]`), live `attach`, per-task logs, wall-clock cost receipts
- **Sound by construction** — spec → contract → test pyramid (800+ tests, incl. E2E against a stub agent + scratch git repos; no network in CI)

## Quick start

A five-minute walkthrough: build af, declare one task and one worker, and run
a campaign. Full field references live in the
[Task schema](#task-schema-configtasksjson) and
[Worker schema](#worker-schema-configworkersjson) sections below.

### 1. Build

```sh
cargo build --release            # produces target/release/af
```

### 2. Declare a task

Start with one small task:

```json
// config/tasks.json
{ "tasks": [ {
    "id": "hello",
    "title": "Add a hello module",
    "scope": ["src/**"],
    "accept": "test -f src/hello.rs",
    "acceptance_prose": "src/hello.rs exists and declares pub fn hello()."
} ] }
```

### 3. Declare a worker

```json
// config/workers.json
{ "defaults": { "accept_timeout_s": 600, "max_attempts": 2 },
  "workers": [ {
    "name": "glm",
    "provider": "zai",
    "model": "glm-5.2",
    "api_base": "https://api.z.ai/api/paas/v4",
    "api_key_env": "ZAI_API_KEY",
    "enabled": true,
    "cli": "builtin",
    "max_turns": 48
} ] }
```

`api_base` is any OpenAI-compatible `/chat/completions` URL (z.ai, OpenRouter,
a litellm proxy, a local vLLM…); `api_key_env` names the env var af reads the
key from. This worker uses `"cli": "builtin"` — af's native in-process harness
— so no external agent CLI is installed on this machine.

Workers that have a proven (or chronic-failure) record on real campaigns are
listed in [`docs/workers.md`](docs/workers.md) (`af validate` warns when a
worker names an excluded model id).

### 4. Point af at your repository

```sh
export AF_REPO_DIR=/path/to/repo/being/modified   # the repo tasks modify
# AF_STATE_DIR is optional: unset → ~/.local/state/agentflow/<repo-basename>/
# (see "Campaign home" below). Pin it to keep receipts inside a chosen dir.
export ZAI_API_KEY=...                            # whatever api_key_env names
```

### 5. Validate, preview, run

```sh
./target/release/af validate --tasks config/tasks.json --workers config/workers.json \
    # pre-flight: config schema, dependency cycles, duplicate ids, no enabled workers — dispatches nothing

./target/release/af run --dry-run --tasks config/tasks.json --workers config/workers.json \
    # prints the plan and budget, creates nothing

./target/release/af run --tasks config/tasks.json --workers config/workers.json \
    # the campaign: worktree → agent → gate → merge, retries on failure
```

### 6. See what happened

```sh
./target/release/af status      # per-task board: done / running / failed
./target/release/af cost        # the spend ledger, per-worker trust, waste
```

### Environment variables (`AF_*`)

af reads its configuration from `AF_*` environment variables. Defaults assume
the config files and state dir live under the current directory.

| Variable | Meaning (default) |
|----------|-------------------|
| `AF_REPO_DIR` | The repository tasks modify — base for branches, worktrees and merges (`.`) |
| `AF_STATE_DIR` | Where receipts, the pid file and worktrees live (default `$XDG_STATE_HOME/agentflow/<repo-basename>/`, i.e. `~/.local/state/agentflow/<repo-basename>/` — see [Campaign home](#campaign-home); an explicit value is used exactly as given) |
| `AF_WORKTREE_ROOT` | Where task worktrees are created (`<state>/worktrees`) |
| `AF_TASKS_JSON` | Tasks file (`config/tasks.json`) |
| `AF_WORKERS_JSON` | Workers file (`config/workers.json`) |
| `AF_PROMPT_FILE` | Prompt template file (default `prompts/worker.md`); re-read for every rendered prompt, so an edit takes effect on the next attempt. `{{TASK_ID}} {{TASK_TITLE}} {{ATTEMPT}} {{MAX_ATTEMPTS}} {{SCOPE}} {{ACCEPTANCE}} {{ACCEPT_CMD}} {{MODEL}} {{PROVIDER}} {{CONTEXT}} {{PREVIOUS_ERROR}}` are substituted; `{{#CONTEXT}}…{{/CONTEXT}}` drops when the task declares no context, `{{#CONFLICT}}…{{/CONFLICT}}` renders only on a merge-conflict retry, and `{{#MEMORY}}…{{/MEMORY}}` renders only for workers with `"mcp": true`. |
| `AF_MCP_JSON` | Override path for the MCP config (default discovery: `~/.pi/agent/mcp.json`, then `<repo>/.pi/mcp.json`); only consulted for workers with `"mcp": true`. |
| `AF_REPOS_JSON` | Multi-repo map for campaigns spanning several repos (falls back to `<tasks dir>/repos.json`) |
| `AF_MAX_PARALLEL` | Cap on concurrently running tasks. `0` (default) = one slot per currently-**enabled** worker, recomputed on every hot reload — append a worker to `workers.json` mid-run and the pool grows, set one `enabled: false` and it shrinks. A non-zero value is a fixed ceiling never recomputed. |
| `AF_BRANCH_PREFIX` | Prefix for worktree branches (`tf`) |
| `AF_POLL` | Poll interval of the run loop, in seconds (`15`) |
| `AF_GATE_ENV` | Extra `K=V K2=V2 …` environment injected into `accept` gate commands (`""`) |
| `AF_AGENT_TIMEOUT_S` | Per-attempt wall-clock limit before the agent is killed. Precedence: this variable > the campaign's `defaults.agent_timeout_s` > `3600`. |
| `AF_AGENT_STALL_S` | Kill the agent after N seconds without output (`0` = off) |
| `AF_AGENT_MAX_TURNS` | Default turn cap for builtin workers (`0` → 32) |
| `AF_MAX_WALL_CLOCK_S` | Campaign spend ceiling in seconds (`0` = unlimited — [details](#campaign-budget-af_max_wall_clock_s)) |
| `AF_MAX_TOKENS` | Campaign spend ceiling in tokens (`0` = unlimited — [details](#campaign-token-budget-af_max_tokens)) |
| `AF_SANDBOX_CMD` | Command prepended to the agent argv, e.g. `firejail --net=none` (`""`) |
| `AF_AGENT_ENV_PASSTHROUGH` | Comma-separated env vars the agent child may additionally inherit |
| `AF_NO_REUSE` | `1` disables reusing an archived branch that already satisfies a task's scope |

The legacy `TF_*` names are still read as a fallback when the `AF_*` twin is
unset, but are deprecated: using one prints a one-time
`warning: TF_X is deprecated; use AF_X instead` notice on stderr. When both are
set, `AF_*` wins.

### Docker / Nix

`flake.nix` builds af and a campaign-runner image (af + git, cargo, rustc,
gcc, bash, coreutils — enough for cargo-gated tasks end to end):

```sh
nix build .#default -o result-af          # plain binary        → result-af/bin/af
nix build .#static -o result-af-static    # fully static musl    → result-af-static/bin/af (any Linux, no glibc requirement)
nix build .#image -o result-image         # docker image         → result-image

docker load < result-image
docker run --rm -v "$AF_REPO_DIR":/repo -v "$PWD/config":/config \
    -e AF_REPO_DIR=/repo -e AF_STATE_DIR=/state \
    agentflow:0.7.0 run --dry-run --tasks /config/tasks.json --workers /config/workers.json
```

With the entrypoint set, everything after the image name is af arguments
(`docker run agentflow:0.7.0 --version`).

For fleet rollouts, container-built Linux binaries (no nix required) come from
`scripts/dist/build-x64.sh` / `scripts/dist/build-arm64.sh` → `/tmp/af-dist/`
(glibc ≥ 2.32 floor). Windows hosts run af inside WSL as that same Linux
binary — there is deliberately no native Windows build.

## Versioning & releases

`af --version` is derived from **git at build time**, so every build carries a
unique, human-readable version with no manual version bumps in between:

- `0.1.0+<commitcount>.<shorthash>` — `<commitcount>` is
  `git rev-list --count HEAD` (monotonic), `<shorthash>` is
  `git rev-parse --short=7 HEAD`. Two different builds never collide.
- a `.dirty` suffix is appended when the tree has uncommitted changes at
  build time.
- Plain `X.Y.Z` is printed exactly when the build sits on a semver release
  tag (`0.2.0` or `v0.2.0`) with a clean tree.
- Outside a git checkout, `af --version` falls back to the plain crate
  version. The build never fails because of git — versioning is metadata,
  not a gate.

### Cutting a release

```sh
bash scripts/bump-version.sh 0.2.0   # bumps Cargo.toml, syncs README docker tags,
                                     # builds, verifies `af --version`, commits + tags v0.2.0
git push && git push --tags
```

`bump-version.sh` takes care of the whole flow: bump the single source of
truth (`Cargo.toml`), keep the README's docker tags in sync, build, smoke-test
`af --version`, commit, and cut the `vX.Y.Z` tag. A build on that tag with a
clean tree is exactly what prints the plain version.

### Prebuilt binaries

Every GitHub release ships both tarballs plus a `SHA256SUMS` file
(`af-linux-x64-vX.Y.Z.tar.gz`, `af-linux-arm64-vX.Y.Z.tar.gz`), built
automatically by `.github/workflows/release.yml` when a `v*` tag is pushed
(x64 native, arm64 via cargo-zigbuild with a glibc 2.31 baseline). To install the
x86_64 build:

```sh
curl -sfL https://github.com/tobias-weiss-ai-xr/agentflow/releases/download/v0.1.1/af-linux-x64-v0.1.1.tar.gz | tar xz
sudo install -m0755 af /usr/local/bin/af
af --version
```

> On hosts with glibc < 2.32 (e.g. Debian 11) the prebuilt binaries won't run —
> install rustup, clone the repo, `cargo build --release`, and install
> `target/release/af`.

## CLI

`af stop` — cooperative stop: writes the stop flag into the state dir and
SIGTERMs the orchestrator recorded in `af.pid`. A running `af run` stops
NEW dispatches on its next poll, lets in-flight attempts finish through the
normal reap path, then exits 3. Hard kills remain safe (the startup heal
records interrupted attempts and resumes cleanly); `af stop` just spares the
in-flight agent turns. Hot-reload: `af run` re-reads tasks/workers files each
poll round when their mtimes change — a scope/accept fix reaches the next
retry without a restart (a broken file keeps the last good config and warns
once).

```
af run [--once] [--dry-run] [--no-director] [--worker NAME] [--task ID] [--poll SECS]
af status [--json]
af api status [--json] | results --task ID
af attach ID
af cost [--task ID] [--last] [--since DATE|UNIX_TS] [--export PATH|-]
af evidence --task ID [--out PATH]
af decisions
af clean [--dry-run]
af recover --task ID [--attempt N] [--dry-run]
af validate [--worker NAME]
af stop
af campaign new <name> [--repos FILE] | ls [--json] | rm <name> [--force]
            | migrate <state-dir> [--name <name>]     # see "Campaign home"
af --version | -V      # prints the build version — see "Versioning & releases"
```

`af cost --export PATH` writes the receipts the report's filters select as
JSON Lines instead of the report — exactly one JSON object per receipt,
schema version 1, with a stable key set; `-` writes the records to standard
output (the `exported <N> receipts to <PATH>` summary line then goes to
stderr), any other path is replaced atomically.
`af evidence --task ID [--out PATH]` prints one JSON document joining the
task's declaration, its receipts, the journal records naming it and the git
facts of its merge; `--out PATH` replaces the file atomically.

### Exit codes

| Code | Meaning |
|------|---------|
| `0` | Done — every in-scope task reached `done` (or `--dry-run`/`--once` finished its work); with a campaign `goal`, only when the `done` gate exits 0 once the board is green |
| `2` | Configuration error, unknown flag/command, or **deadlock** (no task can make progress) — with a declared director, only after it was consulted and added nothing |
| `3` | Stopped early — the wall-clock **or token** budget was exhausted before every in-scope task could be started |
| `4` | Goal unmet — the board is green but the campaign's `done` gate fails and the director is absent, disabled, out of rounds, or created no new work (see [Goal-directed campaigns](#goal-directed-campaigns-director)) |

### Campaign budget (`AF_MAX_WALL_CLOCK_S`)

A campaign can be given a spend ceiling in seconds. `AF_MAX_WALL_CLOCK_S`
(default `0`) is compared against the sum of `wall_clock_s` over the
receipts for the in-scope tasks — the exact TOTAL `af cost` reports, so the
ceiling is enforced against the same ledger the report shows (receipts are
persisted, so the cap survives restarts and counts across runs).

- `0` = **unlimited**, the legacy behaviour — exactly as before.
- When the measured spend is **at or above** the cap, `af run` stops
  dispatching **new** attempts; attempts already in flight are allowed to
  finish (a running attempt is never killed). It prints one diagnostic
  naming the spend, the cap, and how many in-scope tasks were not started,
  then exits `3`.
- **Completion wins**: a campaign whose in-scope tasks are all already
  `done` exits `0` even when the measured spend exceeds the cap.
- `af run --dry-run` prints the same budget line when the spend is already
  over the cap, still creating nothing and still exiting `0`.

### Campaign token budget (`AF_MAX_TOKENS`)

A campaign can also be given a spend ceiling **in tokens**. `AF_MAX_TOKENS`
(default `0`) is compared against the sum of the `tokens` field over the
receipts for the in-scope tasks — the same `TOKENS` column `af cost`
reports, so the enforced number is the number the operator sees. Receipts
are persisted, so the cap survives restarts and counts across runs; a
receipt with no recorded tokens (`tokens: None`, e.g. an interrupted
attempt or a CLI worker without token capture) contributes `0`.

- `0` = **unlimited**, the legacy behaviour — exactly as before.
- When the measured token spend is **at or above** the cap, `af run` stops
  dispatching **new** attempts (in-flight attempts still finish) and exits
  `3` with a diagnostic naming the spend, the cap, and the count of
  not-started tasks. Either ceiling — wall-clock or tokens — can stop a
  run; the diagnostic names which one bit.
- **Per-task cap**: a task may declare its own `max_tokens` (e.g. `50000`).
  Before each dispatch, `af` sums that task's receipts; when the sum is
  **at or above** the per-task cap, the task is marked `failed` with a
  reason naming the spend and the cap, and no further agent is dispatched
  for it. `0` (or absent) = no per-task cap. The per-task cap composes with
  the campaign cap, `max_turns`, and `max_attempts`.
- `af run --dry-run` prints the token budget line when the spend is already
  over the cap, still creating nothing and still exiting `0`.

`af cost` aggregates the receipts every attempt appends to `state/receipts/`.
Plain `af cost` totals every attempt; `--last` narrows to the most recent
receipt per task (the greatest `ts`, ties broken by the greater attempt
number) so retries are not double-counted; `--since DATE|UNIX_TS` keeps only
receipts with `ts >=` the instant — `DATE` is `YYYY-MM-DD` (UTC midnight) or
a bare unix timestamp, applied before `--last` so `--last --since D` is
"the latest attempt per task since D". The window flags compose with each
other and with `--task ID` (which narrows the table rows); the TOTAL line
and the per-worker trust block are always computed over the selected receipts only.

The table also carries a `TOKENS` column: it sums the `tokens` recorded on
the selected receipts and shows `-` when they carry none, so a report over
legacy receipts reads exactly as it did before the column existed. In JSON
output mode the receipt is the cost ledger, so a FAILED attempt records the
tokens it spent too — a scope violation, a gate failure or a merge conflict
happens after the agent has already run, and those are the most expensive
failures of all.

Both tables also carry a `COST` column — an estimate of expense derived
from the basis each worker DECLARES (see `params_b` / `price_per_mtok_usd`
in the worker schema below), so the report answers "who is burning my
budget?" even when no provider reports a price. A worker with a declared
price shows real dollars (`$` + four decimals, computed from its recorded
tokens — summed over a task row's attempts); a worker with only `params_b`
shows its relative RATE (`1.25x` — a task row spanning several workers
shows the token-weighted mean); and `-` appears when the worker declares
NEITHER basis, or when the receipt names a worker that is no longer in
`workers.json`. A declared basis is never blanked by missing token data:
the default output mode records no tokens, so a declaring worker shows its
rate (`1.25x`) or its declared price (`$0.6000/Mtok`, unit-suffixed so a
rate is never misread as a spend) rather than `-`. One `cost basis:` line
above the tables states the basis in force — declared prices, the
`params_b` proxy (relative; cheapest declared worker = `1.00x`), or none —
so a proxy can never be misread as money. Receipts naming workers absent
from the config are listed in one `note:` footnote after the tables
(sorted, deduplicated
names with the attempt count): historical receipts routinely outlive
config edits, so this is a note — never an error.

When the agent CLI reports what an attempt actually COST, that measurement is
recorded on the receipt in integer micro-USD (`cost_micros`) and OUTRANKS any
declared basis for the attempt it belongs to. Only a strictly positive report
counts as a measurement: every provider tested here reports `0`, which is
indistinguishable from "not tracked", so a reported zero is recorded as
unknown — never as a measured free run. On a report where any selected receipt
carries a measurement the basis line names the measured source (`cost basis:
provider-reported (USD)`, appending `; N of M attempt(s) estimated from a
declared price`), and a row mixing a measured attempt with an estimated one is
marked `~` (`~$0.0123` — summed dollars with at least one term an assumption),
so an assumption is never presented as a measurement. The row invariants still
hold: a measured+sized row stays `-`, because a dollar amount and a parameter
ratio are incommensurable. A report none of whose receipts carries a
measurement keeps the declared-basis output byte-for-byte, so nothing about a
no-telemetry provider changes.

The report also ends with a waste section: `WASTED: <seconds>s on <failed>
of <total> attempt(s) (<pct>%)`, followed by a `RECOVERED:` line that pairs
salvaged failed attempts with their recovery receipt and excludes them from
`WASTED`, then a `WASTED BY REASON` breakdown
that groups failed attempts by the CAUSE — the text before the first `:` in
the `error` field, trimmed (and `unknown` when the receipt has no error).
Grouping by cause keeps two failures with the same cause but different file
lists in one row, and never truncates the key mid-word; the distinct full
reasons remain visible as indented sub-counts. Like the TOTAL line and the
trust block, the waste figures are computed over the same window-selected
receipts, so `--last` / `--since` narrow the waste alongside the rest of the
report; a window whose receipts contain no failures reports `0.0s` and omits
the reason breakdown.

A failed attempt's committed work is never destroyed — on ANY failure path. A
GATE failure keeps its branch and the retry re-runs only the gate; a SCOPE
VIOLATION, a MERGE CONFLICT, an agent that STALLED, TIMED OUT or exited
non-zero, and an interrupted attempt swept away by the startup heal all archive
the branch as `<branch>-rejected-<unix-ts>` before cleanup and name it in the
receipt's error, so work an agent was already paid for stays recoverable —
while the original branch is still deleted, so the retry starts clean off the
current base. A worker that stalls after an hour of editing is the most
expensive failure the harness has; that work used to be destroyed outright. An attempt lost to a killed orchestrator is
recorded as `interrupted`, and because the worker and the start time are
persisted at dispatch the receipt names that worker (and its model) and
reports `wall_clock_s` as an upper bound — time since dispatch, since the exit
time is unknown. `interrupted` is not a verdict, so it never lowers trust.

`Merged` means the work is in the base, and it is not asserted from an exit
code. If the agent exits 0 leaving a dirty worktree, the harness commits that
tree on the attempt branch BEFORE the scope check runs — so the scope check,
the gate and the merge all judge the same committed content, and an
out-of-scope edit can no longer hide by staying uncommitted. An attempt whose
branch ends up with zero commits ahead of the base is a FAILURE (`agent
produced no change: 0 commits ahead of <base>`), never a silent `Done`; a task
that genuinely needs no change is a `manual: true` task. After the merge the
base is checked to really contain the branch tip before the attempt is reported
merged.

`af recover --task ID` puts that archived work back to use: it re-checks the
archived branch against the task's CURRENT scope and re-runs its acceptance
gate, then merges it on success — without re-invoking the agent. This is what
makes an operator's over-narrow scope cost one re-validation instead of a
re-run. It selects the newest archived branch by parsing the timestamp (never
by git's ordering), exits 2 when there is nothing to recover (or no such task,
or no archived branch for the requested `--attempt`), and exits 1 when the
work still fails its re-check, keeping the branch. The failed attempt's receipt
is left untouched: recovery does not rewrite history, it reuses it. `--dry-run`
reports what it would do and changes nothing. `--attempt N` restricts the
selection to archives whose name encodes that attempt number (legacy
attempt-less archives parse as attempt 0). Recovery appends a non-verdict
`recovered` receipt (wall-clock 0) so `af cost` can distinguish salvaged work
from wasted: a `RECOVERED:` line shows the reclaimed seconds and the failed
receipt is excluded from `WASTED`.

`af run` now makes that recovery decision by itself: before dispatching an
agent for a task it looks for an archived branch of that task whose changed
paths already satisfy the task's CURRENT `scope`, and when one qualifies it
re-runs the gate on that branch and merges it — printing `↺ <id> reused
archived branch <name>` — without invoking an agent at all (a reuse is not an
attempt and leaves no receipt). A candidate that is out of scope or fails its
gate is left in place and the campaign dispatches an agent as usual, so this
can only ever save money: the gate stays the sole arbiter of what merges.
`AF_NO_REUSE=1` turns it off for an operator who wants a clean re-run.

A receipt file that cannot be parsed (a torn write from an interrupted
campaign) is reported by name with one `warning:` line — `af cost` and
`af status` load receipts through the checked loader — and is never allowed
to block the command: the readable history is still accounted for.

## Goal-directed campaigns (director)

A campaign may declare a **goal** at the top of `config/tasks.json`. With a
goal, the board being green is no longer enough: `af run` runs the goal's
`done` gate from the repository root on the base branch once every in-scope
task is `done`, and the run exits `0` only when that gate exits `0`.

```json
{
  "_meta": { "campaign": "docs-refresh" },
  "goal": {
    "statement": "Every README in examples/ names the current CLI flags",
    "done": "test -f examples/FLAGS_OK",
    "done_prose": "A script greps every README for --no-director and writes FLAGS_OK",
    "director": {
      "worker": "boss",
      "max_rounds": 8,
      "max_new_tasks": 20,
      "check_every_rounds": 0,
      "max_cost_usd": 25.0
    }
  },
  "tasks": [ … ]
}
```

| Field | Description |
|-------|-------------|
| `statement` | The goal in one sentence — goes into every director request |
| `done` | Shell command, run like an accept gate (`AF_GATE_REPLAY` in the env, POSIX shell); exit 0 = goal met |
| `done_prose` | Optional natural-language success criteria for the director |
| `director.worker` | Name of an **enabled** worker (CLI or builtin) that answers the consultations. It never executes campaign tasks — the router skips it |
| `director.max_rounds` | Consultations the director gets (default `8`) |
| `director.max_new_tasks` | Tasks the director may add (default `20`) |
| `director.check_every_rounds` | Consult every N dispatch rounds (default `0` = never) |
| `director.max_cost_usd` | Optional cost ceiling; each quarter of it is a decision point |

A `goal` without `done`, a `director.worker` naming no enabled worker, or a
non-positive limit is a configuration error (`af validate` names the field).
Without `director`, the goal still contributes its done gate and the `4`
exit code; without `goal`, nothing changes at all.

**The director is advisory.** It is a worker like any other (the same
`command`/`cli`/`mcp` fields, the same sandbox and env discipline) that
receives one prompt per consultation and answers with a JSON array of typed
actions — `add_task`, `revise_task`, `retry_with_hint`, `spawn_subtask`,
`request_budget`, `declare_done`, `give_up`. Every action is validated
before it takes effect (unique id, non-empty scope, an `accept` gate unless
`manual`, only the editable fields of a not-yet-done task, re-arm budget of
at most `2 × max_attempts`) and applied by rewriting `tasks.json`
atomically — so the hot-reload picks the new work up and it goes through the
same accept gate, scope guard and merge as a hand-written task. There is no
action that marks a task done, merges a branch, edits the goal or bypasses a
gate: the director can only *edit the task list*, never the verdicts.

The director runs single-turn without tools, so the request carries the repo
as the director may scope it: a bounded map of relative source paths (`git`
build dirs skipped, files under the existing tasks' scope prefixes first),
next to the rule that a scope entry must be an existing path or a new
file/directory directly inside an existing one. `add_task` entries that
break it are ignored with the path and the missing directory named — a
director that has never seen the repo otherwise scopes tasks to invented
layouts, where nothing is compiled and a worker can only fail or fake the
gate. The hot-reload does not reach an attempt already in flight: its gate
and scope are the task as it was at dispatch.

**Decision points.** The director is consulted only when (a) the scheduler
detects a deadlock, (b) a task exhausts its retries (one consultation per
reap, naming the tasks and their receipt history), (c) the board is green
but the `done` gate fails, (d) the campaign's spent cost crosses the next
quarter of `max_cost_usd`, or (e) every `check_every_rounds` dispatch
rounds. Between decision points nothing is spent on the director; past
`max_rounds`, past `max_new_tasks`, or past `max_cost_usd` the loop proceeds
as if the director had answered `give_up` (the journal records why). The
limits belong to the **campaign**: a resumed run inherits the consumed
rounds and tasks from the journal.

**Journal and status.** Every consultation appends one record to
`<state dir>/director.jsonl` (round, reason, task summary, raw response,
each action with `applied`/`ignored` and why, measured cost and duration);
the request prompts land in `<state dir>/prompts/director-<round>.md` and
the director's spend is ledgered under the synthetic task id `__director__`.
`af status` prints a `director: R/max consultations used, T/max tasks
added, last reason …` line and `af status --json` carries a `director`
object — only when a director is declared.

**Flags.** `af run --no-director` skips every consultation for that run
(nothing is journaled) while keeping the done gate and the exit-code
contract. `af run --dry-run` prints the worker and the decision points it
would be consulted at, and never contacts it. `--once` never consults
either — there is no loop to act on the answer — but a declared done gate
still decides between `0` and `4` when the single round finishes the board.

## Decision layer

A campaign may declare a **decision layer** next to the goal: a small
decide worker that judges only what the deterministic rules cannot decide
(ADR-18). It never executes tasks and never talks to a model provider
directly (ADR-1): it is an ordinary `command` worker whose command calls a
decide-server — one HTTP round trip, one forward pass, a probability
distribution over at most five options (`scripts/decide-shim.py` is the
stdlib reference shim).

```json
{
  "decisions": {
    "worker": "judge",
    "apply_at": 0.9,
    "escalate_at": 0.45,
    "timeout_s": 10
  },
  "tasks": [ … ]
}
```

| Field | Description |
|-------|-------------|
| `worker` | Name of an **enabled** worker with a `command` — the decide worker. It is excluded from all task routing (UCB1 and cascade), even when a task's cascade names it |
| `apply_at` | Top probability from which an answer is applied directly (default `0.9`) |
| `escalate_at` | Top probability from which the answer's leaning is handed to the director (default `0.45`); below it, and on every error, the pre-existing policy applies (**fail open**) |
| `timeout_s` | Wall-clock bound per question (default `10`) |

**Triage.** When an attempt fails and the rules leave it undetermined —
not a repeated identical gate failure, not the attempt ceiling, not an
infra-class error — the decide worker gets two bounded questions: `fault`
(whose fault: `agent` / `task_spec` / `infra_config` / `gate_flaky` /
`scope_conflict`) and `next` (what to do: `retry` / `escalate_cascade` /
`give_up` / `needs_revision`). In the apply band the answer takes effect
on existing rails: re-arm as today, set the task's escalation flag (the
next agent-running attempt dispatches on the cascade's strongest worker),
fail the task now without burning the remaining attempts, or consult the
director with reason `triage`. A `fault` of `infra_config` at the apply
band prints one campaign-wide warning per task — the same fault will
likely sink every sibling — and changes nothing else.

The decide worker is declared like any other command worker; the shim
takes the endpoint from the orchestrator's environment:

```json
{
  "name": "judge",
  "provider": "openai",
  "model": "gemma-4",
  "enabled": true,
  "cli": "unused",
  "command": "python3 scripts/decide-shim.py {prompt}"
}
```

```sh
export AF_DECIDE_URL=http://127.0.0.1:8787/decide   # decide-server (default)
```

**Pre-screen.** In front of every director consultation (after the skip
conditions, so skipping costs no round) the decide worker answers one
question: `proceed`, `intervene`, `declare_done` or `give_up`. An
apply-band answer other than `intervene` removes the consultation — the
pre-screen can only ever remove a consult, never add one, and never
choose the director's action.

**Audit.** Every question lands in `<state>/decisions.jsonl` (options,
probabilities, raw probabilities, band, action taken — or why none was
applied, `calibrated`, measured time), every invocation leaves a zero-cost
`__decide__` receipt so deciding time shows in `af cost`, and
`af decisions` renders the report: per question and checkpoint the band
counts, the top answers, the mean confidence — and, for triaged re-arms,
how many of the following attempts actually passed (`realized`). A
response with `calibrated: false` is flagged: probabilities from an
uncalibrated model may be sharper than they should be. A campaign without
a `decisions` block behaves byte-for-byte as before.

## Campaign home

Every campaign used to leave `config/<name>/`, a `state-<name>/` dir and a
`state-<name>-launch.sh` in the repo root — 70 such entries in agentflow's
own repo before this landed. `af campaign` gives each campaign a **home**
outside the repo and keeps the two things a campaign needs together:

```
$XDG_DATA_HOME/agentflow/campaigns/<name>/     ← the home (default ~/.local/share/…)
  tasks.json  workers.json  repos.json          the config
  launch.sh                                     generated launcher: pins AF_STATE_DIR
                                                to the state dir below, runs af
  legacy-launch.sh                              (migrate only) your original launcher
$XDG_STATE_HOME/agentflow/campaigns/<name>/    ← receipts, logs, af.pid, worktrees
                                                (default ~/.local/state/…)
```

| Command | What it does |
|---------|--------------|
| `af campaign new <name> [--repos FILE]` | Creates the home atomically (a refused name leaves nothing behind) with an executable `launch.sh` and config scaffolds; `launch.sh` is location-independent and forwards extra `af run` args (`./launch.sh --dry-run`). |
| `af campaign ls [--json]` | Every home: name, task count, last activity. |
| `af campaign rm <name> [--force]` | Removes home + state dir. Refuses while a run holds the state lock (naming the pid); asks `y/N` unless `--force`. |
| `af campaign migrate <state-dir> [--name <name>]` | Moves a legacy `<repo>/state-<name>/` (never deletes; copy+verify across filesystems) to its XDG state dir, copies the sibling `state-<name>-launch.sh` into the home as `legacy-launch.sh` with `AF_STATE_DIR` rewritten, and replaces the root launcher with a 5-line delegate so old invocations keep working. Refuses a non-state dir and an occupied target. |

`python3 -m taskfile.gen <spec.py>` follows the same layout by default (the
launcher still `cd`s to the repo, where `./target/release/af` lives); pass
`--out-root DIR` for the old in-repo layout.

**The one default change (breaking for un-pinned runs):** with `AF_STATE_DIR`
unset, `af` used to write `./state` inside the repo. It now writes to
`$XDG_STATE_HOME/agentflow/<repo-basename>/` (`XDG_STATE_HOME` unset →
`~/.local/state`; `HOME` unset too → `./.af-state`). `<repo-basename>` is the
last path component of `AF_REPO_DIR`, or of the current directory when
`AF_REPO_DIR` is unset. An explicit `AF_STATE_DIR` is honored exactly as
before — every fleet launcher pins one, so nothing running moves. When `af
run`/`af status` are started from a git work tree that still holds legacy
`state`/`state-*` entries and no state dir is pinned, one hint line names
`af campaign migrate`.

## Campaign monitoring

A running campaign needs no dashboard: the state dir (default
`~/.local/state/agentflow/<repo-basename>/`, override with `AF_STATE_DIR` —
see [Campaign home](#campaign-home)) plus four read-only commands answer
"where is my budget going?"

| Command | What it tells you |
|---------|-------------------|
| `af status` | Per-task board over the state dir: state, attempt count, worker, branch — which tasks are running, done or failed (`--json` for scripts) |
| `af attach ID` | Live follow of ONE task's agent: tails `state/logs/<id>.log` until the task reaches a terminal state (Ctrl-C detaches; the campaign keeps running) |
| `af cost` | Spend ledger over `state/receipts/`: TOTAL seconds/tokens, the per-worker trust block (with an `INFRA` column when any worker has infra-class failures), and the `WASTED` breakdown grouping failed attempts by cause; `--task ID`, `--last`, `--since` narrow the window |
| `af stop` | Cooperative stop: writes the stop flag into the state dir and SIGTERMs the pid from `af.pid` — in-flight attempts finish, `af run` then exits `3` (stopped early) |

Beyond the board:

- **Per-task logs** land in `state/logs/<task>.log` under the state dir —
  the raw record to read when the board shows a task stuck or failed
  (`af attach ID` is that file, streamed).
- **Exit codes** of `af run`: `0` = done (every in-scope task reached
  `done`, and the campaign `done` gate — if any — passed), `2` =
  configuration error or deadlock (no task can make progress), `3` =
  stopped early (`af stop`, or the wall-clock/token budget cap was hit
  before every in-scope task started), `4` = board green but the goal's
  `done` gate fails with no director action left.
- **Hot-reload**: `af run` re-reads the tasks/workers config files each
  poll round when their mtimes change — a scope/accept fix reaches the next
  retry without a restart; a broken file keeps the last good config and
  warns once.

For cross-host/always-on monitoring (multi-host dashboard, stale detection)
see [docs/campaign-monitoring-prometheus.md](docs/campaign-monitoring-prometheus.md) —
the same campaign state exported as `af_campaign_*` Prometheus metrics via
node_exporter's textfile collector, plus a ready-made Grafana dashboard.

## Task schema (`config/tasks.json`)

| Field | Description |
|-------|-------------|
| `id` | Unique task id (branch names, status keys) |
| `title` | Human-readable description (injected into the prompt) |
| `deps` | Task ids that must reach `done` first |
| `scope` | File globs the task may modify — contention + enforced for builtin workers (a `write`/`edit` outside scope fails at tool-call time; end-of-attempt enforcement remains for `bash`-tool writes and CLI workers) |
| `touch` | Optional declaration of the files you believe the task MUST edit; `af validate` rejects the config when one is covered by no `scope` entry (that task cannot pass) |
| `accept` | Shell command run in the task's worktree; exit 0 = pass |
| `acceptance_prose` | Natural-language success criteria (injected into the prompt) |
| `context` | Optional per-task context injected into the prompt: a string, or an array of strings joined with newlines — rendered via `{{CONTEXT}}` (the `{{#CONTEXT}}…{{/CONTEXT}}` template section drops when unset). Craft the task's "mission" here — which conventions/sections of the repo to read, invariants to honor, prior failures to avoid — beyond the acceptance prose. Absent/`null`/empty = no context. |
| `manual` | Skip the acceptance gate (manual sign-off) |
| `priority` | Tie-breaker when multiple tasks are ready. **Higher sorts first** (`CRITICAL`=20 > `HIGH`=10 > `MEDIUM`=0 > `LOW`=-10; numbers keep their value). The "P1 = highest priority" convention is the OPPOSITE of af's scale — declare p1-tasks as `"priority": 10` (or `"HIGH"`), not `1`. |
| `gate_replay` | Whether the gate is replay-safe (default `true`); `false` = side effects |
| `max_turns` | Per-task turn cap for builtin workers (overrides the worker's `max_turns`, then `AF_AGENT_MAX_TURNS`, then 32). **Evidence from 151 receipts: budget 24–32 for write+commit+gate tasks — 12–16 is demonstrably too tight** (turn-cap deaths at caps 14/16/22/24 on doc, readme, and config chores), and gate-heavy tasks (e.g. a whole-workspace `cargo clippy` in `accept`) need 32–48+; keep the gate as narrow as the scope. After a `turn cap N reached` failure, the retry automatically runs with `2 × N` (clamped to `max(128, 2 × max_turns)`, so a retry never gets less than the attempt that died) — it survives `--resume`. |
| `max_tokens` | Per-task token ceiling (default `0`/absent = no cap): before each dispatch af sums this task's receipts and, at/above the cap, marks the task `failed` with a reason naming the spend and the cap — no further agent runs for it. Composes with `AF_MAX_TOKENS`, `max_turns` and `max_attempts`. |
| `readonly` | `true` = investigation-only: the builtin harness rejects `write`/`edit`, the attempt counts done on a normal agent stop (no gate, no merge) |
| `cascade` | Ordered list of worker names tried CHEAPEST-FIRST across attempts: attempt 1 runs `cascade[0]`, attempt 2 escalates to `cascade[1]`, and so on — a hard task pays only the escalation it needs. When the attempt is past the cascade, the worker is busy, or it is disabled, af falls back to normal UCB1 routing. An explicit `--worker` pin overrides the cascade. The acceptance gate stays the sole arbiter (a cascade only changes WHO is dispatched). Validation rejects unknown worker names, duplicates, and an empty array. |
| `verify` | `true` = verification task: the acceptance gate is the sole deliverable; the branch is archived (never merged) and the receipt records `verified`. Rejected with `manual`, `readonly`, or no `accept` gate. |

Replay contract: the `accept` command MUST be idempotent; declare
`gate_replay: false` for a gate with side effects — an interrupted such gate
is settled as failed instead of re-run. The gate process receives the
decision in `AF_GATE_REPLAY` (`1`/`0`).

Gates (and the builtin agent's `bash` tool) run via `/bin/sh -c` on unix;
on Windows `af` prefers a POSIX `sh` on PATH (git-bash) and falls back to
`cmd /C` only when none exists — author gates in POSIX shell.

## Worker schema (`config/workers.json`)

`defaults` (`accept_timeout_s`, `max_attempts`, `retry_delay_s`, `agent_timeout_s`,
`assume_price_per_mtok_usd`, `require_cost_basis`)
plus a `workers` list: `name`, `provider`, `model`, `api_base`, `api_key_env`,
`enabled`, `cli` (agent CLI binary; default `pi`), the optional
cost-basis declarations `params_b` / `price_per_mtok_usd` (below), and the
optional `mcp` tri-state (below). Each
worker runs at most one task at a time.

`agent_timeout_s` bounds one attempt and is read from the campaign here unless
`AF_AGENT_TIMEOUT_S` is set in the environment (which wins); the default is
`3600`. `af run --dry-run` prints the value the campaign actually got.

`assume_price_per_mtok_usd` is a campaign-wide price used as the LAST rung of
the cost-basis ladder, so a worker that declares nothing about its own expense
is still comparable with one that does. It never outranks a worker's own
declaration, and `af cost` marks a basis that came from it as assumed.
`require_cost_basis: true` turns a basis-less enabled worker from a warning
into a load-time error.

The special `cli` value `"builtin"` needs no external agent binary:

- `cli`: agent CLI binary (default `pi`). **`"builtin"`** runs af's native in-process harness instead — no external agent CLI needed; the worker then requires `api_base` (OpenAI-compatible `/chat/completions`) and optional `api_key_env`, supports `max_turns` (default 32, `AF_AGENT_MAX_TURNS`), and reports measured token usage on every receipt. Tools: `bash`, `write`, `edit` in the worktree.

`retry_delay_s` (default `0`, strictly opt-in) is the backoff between
attempts of the SAME task: after a failed attempt that will be retried,
the task waits this many seconds before its next attempt starts. The wait
rides the retry path only — first attempts, tasks that merge on the first
try, and every other worker's dispatches are never delayed (each paced
retry is announced in the run log). It mainly helps against provider rate
limits; since the agent run dominates a campaign's cost, an unexplained
pause per retry is otherwise pure added wall-clock, so `0` (no delay) is
the default and a campaign that wants backoff sets it explicitly.

**Gate-failure defect detection**: when two independent agent-driven
attempts of the same task die at the acceptance gate with byte-identical
output (same exit code, same failing tail), `af run` marks the task
`failed` immediately with reason `repeated identical gate failure (…) —
task design defect`, stopping further retries. Gate-only reruns (re-runs
of the same committed work, wall-clock < 5 s with no agent turns) are
skipped as comparison targets — only two INDEPENDENT agent runs producing
identical gate output trigger the stop. The detection uses persisted
receipts, so it survives crash and resume.

**Adaptive per-worker backoff**: a worker whose attempt fails as
infrastructure (`failure_class: "infra"` — provider 4xx/5xx, rate limit,
transport/harness timeout) is cooled down before it can be picked again,
escalating 30 s → 60 s → 120 s → 240 s → 300 s ceiling. Any verdict
(merged, verified, or non-infra failed) resets the escalation to level 0.
A solo worker (only one enabled) is capped at 30 s so the campaign keeps
retrying rather than idling for minutes.

Tasks accept an optional `repo` field: `""` (default) or `"main"` target the
main repo (`AF_REPO_DIR`); other names must appear in `repos.json` (next to
tasks.json or via `--repos`/`AF_REPOS_JSON`) — e.g.
`{"repos": {"docs": "../docs-site"}}`. Unknown names warn and fall back.

Two optional fields let a campaign DECLARE how expensive each worker is —
they are the operator's declaration, used only when the provider reports no
price (agentflow never guesses a model's size from its name):

- `params_b` — model size in billions of parameters, a proxy for expense.
- `price_per_mtok_usd` — real price in USD per million tokens, when the
  operator knows it; a declared price beats the `params_b` proxy.

Both absent = neutral (no opinion), so an existing workers.json keeps
working unchanged. A declared value must be finite and positive — otherwise
loading fails with an error naming the worker and the field — and an
enabled worker declaring neither field gets a one-line warning at load time
(cost estimates will be neutral for it); a disabled worker never warns.

### Cost basis

Both fields are optional per-worker and are the operator's declaration —
agentflow never guesses a model's size from its name. `price_per_mtok_usd`
is a flat USD price per million tokens (blended input+output): estimates for
that worker come out as real dollars. `params_b` declares a params-based
basis (model size in billions of parameters): a proxy for expense that gives
provably-reproducible RELATIVE estimates (`N.NNx` ratios, never `$`). A
declared price beats the `params_b` proxy: if a worker declares both, the
price is used and the size is ignored. The values below are illustrative
examples, not real quotes:

```json
// config/workers.json (excerpt)
{ "workers": [
  { "name": "turbo", "provider": "openai", "model": "turbo-latest",
    "price_per_mtok_usd": 0.11 },  // EXAMPLE — turbo-tier flat price, blended $/Mtok
  { "name": "glm", "provider": "zai", "model": "glm-5.2",
    "params_b": 355 }              // params proxy instead of a price
] }
```

When an ENABLED worker declares neither field, `af validate` (and every
config load) prints `worker <name> has no cost basis (params_b or
price_per_mtok_usd): cost estimates will be neutral for it` (disabled
workers never warn), and `af cost` then shows `-` in that worker's COST
column because there is no basis to price its tokens with.

## Worker memory & MCP tools (`"mcp": true`)

By default a worker sees the task prompt only. The optional tri-state
worker field `mcp` opts a worker into a richer capability surface:

- **absent (default)** — legacy behaviour, byte-for-byte: no argv change,
  no memory/MCP tools. An existing workers.json loads and dispatches
  unchanged.
- **`false`** — capabilities explicitly OFF: a `cli: "pi"` worker gets
  pi's documented `--no-mcp` kill switch appended to its argv; other CLIs
  are left untouched (af never invents flags for unmodeled CLIs).
- **`true`** — capabilities ON:
  - **Persistent memory** — builtin workers gain `memory_search`,
    `memory_store`, and `memory_stats` tools backed by the same JSON store
    the interactive pi sessions use (`~/.pi/agent/memory/experiences.json`,
    override with `PI_MEMORY_STORE_DIR`). Entries are appended in
    pi-memory's schema (`mem_<counter>_<ms>` ids, ISO timestamps,
    importance 1–5) — af never rewrites or deletes existing records;
    pi-memory's own maintenance keeps ownership of the lifecycle. A corrupt
    store degrades to empty results, never a failed attempt.
  - **MCP servers (stdio)** — builtin workers can call tools of the
    servers configured in the first existing file of `AF_MCP_JSON` →
    `~/.pi/agent/mcp.json` → `<repo>/.pi/mcp.json`
    (`{"mcpServers": {name: {command, args, env, cwd, timeout, enabled}}}`).
    Each server is spawned per attempt, handshaked (initialize →
    tools/list), and killed when the attempt ends; tools surface as
    `mcp__<server>__<tool>`. `url` (remote) entries are skipped with a
    warning — stdio only, no network trust surface. A dead server yields
    error results, never a failed attempt.

All worker prompts also gain richer context rendering: `{{ATTEMPT}}` /
`{{MAX_ATTEMPTS}}` orient a retry, `{{#CONFLICT}}…{{/CONFLICT}}` carries
rebase guidance ONLY when the previous attempt died on a git merge conflict,
and `{{#MEMORY}}…{{/MEMORY}}` carries the memory-tool guidance ONLY for
`mcp: true` workers. The shipped `prompts/worker.md` uses all of them.

`mcp.json` env values support `${VAR}` expansion from the orchestrator
environment (unset ⇒ empty string); MCP children get the system basics plus
their declared env — never your full shell environment (same minimal-env
rule as agent sandboxes, ADR-10). A deterministic offline MCP server for
smoke tests ships as `mcp_stub` (same build: `af`'s target dir).

## Sandboxing

The agent CLI executes LLM-directed tool calls, so `af` treats it as untrusted
(ADR-10):

- **Env allowlist** — the agent child sees only system basics, the dispatched
  worker's `api_key_env`, and `AF_AGENT_ENV_PASSTHROUGH` (comma-separated
  extras). Other workers' API keys and your shell secrets are withheld.
- **Git hygiene** — `GIT_TERMINAL_PROMPT=0`, credential helpers disabled:
  no credential popups, no hangs.
- **Wrapper seam** — `AF_SANDBOX_CMD="firejail --net=none"` (or bwrap /
  sandbox-exec / a container) is prepended to the agent argv for real
  filesystem/network containment. Env hygiene alone is not a sandbox —
  see `docs/arc42/08-concepts.md` §8.8 for threat model and recipes.

## Agent CLI compatibility

`af` invokes your agent CLI as:

```
<cli> --provider <name> --model <model> -p @<prompt-file>
```

Any OpenAI-compatible CLI supporting that shape works. `src/bin/example_agent.rs`
is a stub agent (writes a file + commits) used by the test suite and CI.

## Dogfooding / parallel workers

agentflow is built to be run *by* agents, and the fastest way to exercise it
is to dispatch several tasks at once — often across more than one repository —
to two or more workers. Here is a full two-repo / two-worker campaign.

### `config/repos.json`

```json
{
  "repos": {
    "main": "/abs/path/to/agentflow",
    "docs":  "/abs/path/to/docs-site"
  }
}
```

Both forms are valid side by side. A plain string is a path only; an
object entry may also pin the base branch every attempt of that repository
is cut from and merged onto:

```json
{
  "repos": {
    "main":  { "path": "/abs/path/to/agentflow", "branch": "main" },
    "docs":  "/abs/path/to/docs-site"
  }
}
```

With a pinned branch, `af run` refuses to dispatch while the checkout is on
another branch (`waiting: merge target on branch feature/x, pinned main`) and
refuses to merge onto anything but the pinned branch; nothing is spent while
it waits. Unknown keys and a missing `path` are config errors. Without a pin,
the repository records the branch it observed when the attempt's worktree was
created and refuses the merge if the checkout has moved off it since.

### `config/tasks.json`

```json
{
  "_meta": { "project": "dogfood" },
  "tasks": [
    {
      "id": "fix-readme",
      "title": "Document the --repos flag in the README",
      "repo": "main",
      "deps": [],
      "scope": ["README.md"],
      "accept": "grep -q -- '--repos' README.md",
      "acceptance_prose": "README documents the --repos flag.",
      "manual": false
    },
    {
      "id": "fix-docs-index",
      "title": "Refresh the docs site index page",
      "repo": "docs",
      "deps": [],
      "scope": ["index.md"],
      "accept": "git diff --stat --exit-code",
      "acceptance_prose": "Docs index is updated.",
      "manual": false
    }
  ]
}
```

### `config/workers.json`

```json
{
  "defaults": {
    "accept_timeout_s": 600,
    "max_attempts": 3,
    "retry_delay_s": 0,
    "agent_timeout_s": 3600
  },
  "workers": [
    { "name": "opus",  "provider": "anthropic", "model": "claude-opus-4", "api_base": "https://api.anthropic.com/v1", "api_key_env": "ANTHROPIC_API_KEY", "enabled": true, "cli": "pi" },
    { "name": "gpt4o", "provider": "openai",    "model": "gpt-4o",        "api_base": "https://api.openai.com/v1",      "api_key_env": "OPENAI_API_KEY",    "enabled": true, "cli": "pi" }
  ]
}
```

### Invocation

```sh
export AF_REPO_DIR=/abs/path/to/agentflow
# no AF_STATE_DIR → the campaign home (~/.local/state/agentflow/agentflow/);
# or manage this campaign with `af campaign new dogfood` and run its launch.sh.
# The tracked example configs live in examples/dogfood/.

./target/release/af run --dry-run \
    --tasks config/tasks.json --workers config/workers.json --repos config/repos.json
./target/release/af run \
    --tasks config/tasks.json --workers config/workers.json --repos config/repos.json
./target/release/af status
./target/release/af cost
```

`fix-readme` targets repo `main` and `fix-docs-index` targets repo `docs`; they
have no `deps` between them, so the scheduler treats both as ready at the same
time. With two idle workers the two tasks dispatch **in parallel** — one in an
isolated git worktree on `main`, the other on `docs` — each later merging into
its own repo. Swap in `--task`/`--worker` to pin a single task or worker.

### How trust routing picks workers

Every attempt leaves a **receipt** (worker, model, wall-clock time, outcome).
On dispatch, the router replays receipts into per-worker `(wins, attempts)`
stats and, among the currently free workers, picks by **UCB1**:

```
score(worker) =  mean(worker)  +  sqrt( 2 * ln(N + 1) / (n + 1) )
                └─ exploitation ┘   └─ exploration bonus ┘
```

- `mean` = `(wins + 1) ÷ (attempts + 2)` — a **Laplace-smoothed** trust rate,
  so a single attempt can't score a flat `0` or `1`: 0/1 scores ~0.33, 1/1
  scores ~0.67, converging to the empirical rate as attempts accumulate.
  (`af cost`'s TRUST column shows the raw `wins ÷ attempts` rate, so measured
data stays measured; the smoothed version is the routing term only.)
- `N` = total attempts across all workers; `n` = this worker's attempts.

A **failure class** tells the router whose fault a failure was. Every failed
receipt records `failure_class`: `"infra"` when the harness, transport or
environment failed (provider error, missing API key, transport abort,
timeout, stall watchdog, missing binary, git/io error, a silent agent,
native-harness turn cap) and `"agent"` when the work itself was judged
wrong (a non-zero exit whose output names no infra signal, gate failure,
scope violation, zero commits). The reason is the agent's **own**
diagnosis, not just its exit wrapper: a CLI failure with no committed work
reads `agent exited NonZero (code 1); last output: <cause line>` — the
first output line that names an infra signal (CLIs print the cause first,
then remediation hints and a docs path), else the last line — and a worker
that wrote nothing reads `agent produced no output (exit N) after Ts`. So
a misconfigured provider (`No API key found for openai.`) is visible in
`af status` as an `infra` fault, not buried as 160 identical `code 1`s.
An `infra` failure is **not a verdict**: it never enters `WINS` or
`TOTAL`, so a provider outage or a turn-cap death stops poisoning a worker's
trust (it still burns one `max_attempts` retry and its tokens still count in
`af cost`). An `agent` failure lowers trust exactly as before. `af status
--json` surfaces each task's latest `failure_class` (`null` when none).

**Dirty merge target**: `af` never merges into a dirty checkout. Before
dispatching, it checks the merge target; if the operator has uncommitted
changes, the dispatch is **parked** — no attempt spent, no receipt, the log
names the dirty path once, `af status` shows `waiting: merge target dirty
(<path>)` — and resumes by itself the moment the checkout is clean. As a
backstop, `worktree::merge` refuses a dirty target before running `git
merge`, never touching the operator's tree, and the attempt branch is kept
for `af recover`. A gate-passing 30-minute run is never lost to a stray
`M` in `git status`.

**Cascade (escalation) routing** is the per-task counterweight to the global
router: a task may declare `cascade: ["cheap", "pro"]` to start the
cheapest worker and escalate to the next on each retry, so a hard task pays
only the escalation the gate demands. Attempt 1 runs `cascade[0]`, attempt 2
runs `cascade[1]`, and so on; past the cascade — or when the rung is busy or
disabled — routing falls back to UCB1 exactly as without a cascade. An
`--worker` pin overrides the cascade. The acceptance gate stays the sole
arbiter: a cascade only changes WHO is dispatched, never whether work is
accepted.

A tie between equally scoring workers is broken in a fixed order: the cheaper
DECLARED basis (`params_b` / `price_per_mtok_usd`) first, then the strictly
faster measured mean wall-clock (`MEAN_S` in `af cost`, computed over verdict
attempts only — an `interrupted` duration is a placeholder, not a
measurement), then **config order**. A strictly higher score never loses a
tie-break, so measured trust always outranks both. Duration is deliberately
only a tie-break: wall-clock is confounded by task difficulty (the hard tasks
go to the trusted worker), so making it part of the score would penalise a
worker for being given the hard work and starve it.

With no receipts yet, every worker scores the prior mean `0.5` (a tie),
broken in **config order** — the first configured worker (`opus`) takes the
first ripe task and `gpt4o` takes the second, so both run concurrently. As
receipts accumulate, a worker that keeps failing lowers its `mean`, while the
exploration term gives an under-tried (or untried) worker the chance to be
routed past it. `af cost` shows each worker's live trust rate — and the
`MEAN_S` the tie-break reads — so you can watch routing adapt between
campaigns.

## Testing

```sh
cargo test        # 800+ tests: unit (scheduler DAG, contention, deadlock, state,
                  # receipts, config validation, sandbox policy, multi-repo,
                  # UCB1 router, retry context, subprocess contracts) + E2E
                  # (fake agent + scratch git repos — no network)
```

See `docs/arc42/` for the architecture documentation (12 chapters), and
`openspec/changes/` for the spec-driven change history (spec → contract → test).

## Coverage ratchet

CI enforces a **line-coverage floor** so coverage cannot silently rot. The
floor lives in a single place — `.coverage-min` (currently `94.9%`, just
below the measured baseline) — and is checked by `scripts/coverage-gate.sh`, which runs
`cargo llvm-cov --workspace --fail-under-lines "$MIN"`. A drop below the floor
fails the build.

Run it locally (requires `cargo-llvm-cov` + `llvm-tools-preview`):

```sh
./scripts/coverage-gate.sh   # enforces the floor
```

The threshold is a **ratchet: it may only be RAISED**, never lowered to make a
red build green. When new untested code legitimately drops coverage, add tests
for it; only as an explicit, reviewed last resort is the floor itself changed.
See [`docs/coverage.md`](docs/coverage.md) for the full policy.

## License

MIT
