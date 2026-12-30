# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.7.5] - 2026-12-30

### Fixed

- **Measured cost reaches the ledger from builtin-harness workers**: the
  harness now extracts the provider-reported cost from litellm's
  `x-litellm-response-cost` response header (the 1.82.x response body
  carries no cost at all) and from body shapes (`cost`, `usage.cost.total`),
  accumulated across round-trips into the receipt's `cost_micros`. Only
  strictly-positive finite values count — a reported `0` is "not tracked",
  never "free" — so the cost ledger keeps estimate-mode where the provider
  reports nothing and measured-mode where it does.

## [0.7.4] - 2026-12-30

### Fixed

- **Hot-reload silently disabled for `--tasks` runs**: the CLI
  `--tasks`/`--workers` flags now reach `Settings` — the loop's hot-reload
  mtime gate and the `af-run.meta` writer watched the env/meta/default path
  (often the nonexistent `config/tasks.json`) instead of the file the run
  actually loaded, so config edits mid-campaign never took effect (0
  reloads in a 13-hour round, no warning). An unstatable watched path now
  warns once at run start.

### Changed

- **Execute split (SI-EXEC-SPLIT)**: the 4,588-line `src/execute.rs`
  monolith is gone — `src/execute/{mod,task,attempt,gate,scope,env,preserve,
  worktree,prompt}.rs` (pure move, zero CLI/behavior change, split-integrity
  tests). `src/run/mod.rs` slimmed to a thin CLI dispatch over
  `src/run/{loop,cost,reuse,recover,status,dry_run,gate_verdicts,results}.rs`.
- **Dependency-free error slice**: new `src/error.rs` (`Error` enum + 
  `Result` alias — no `thiserror`, thin-deps preserved per ADR-2); typed
  errors wired at the refactored entry points; >= 15 `unwrap()`/`expect()`
  removed from `src/execute/` + `src/run/`, none added.
- **Dispatch-loop perf**: whole-map `run-state.json` saves are debounced per
  tick (heartbeat/bookkeeping ticks no longer rewrite + fsync the entire
  map) and receipt polling reads incrementally instead of reparsing every
  receipt per poll. Regression-pinned by `synthetic_state_scale`
  (`tests/perf.rs`).
- **Audit round**: five module audits (`worktree`, `config`, `state`,
  `run/loop`, `run/mod`); clear bugs fixed with pinning tests, smells filed
  for later slices.
- **Docs drift repair**: `AGENTS.md` architecture map rewritten to the real
  module tree, `docs/module-map.md` documents the execute split.


## [0.7.3] - 2026-12-23

### Added

- **Per-attempt receipt heartbeat**: the orchestrator touches `heartbeat_unix`
  on an in-flight attempt at every poll tick; interrupted attempts report a
  bounded duration (`heartbeat - dispatched_at`) in `af cost` instead of an
  unbounded "time since dispatch". Legacy receipts keep the old wording.
- **Router infra cooldown**: a worker whose last attempt failed with the
  `[infra]` classification is skipped for one dispatch turn (never when it
  is the only enabled worker; trust untouched).
- **Per-task `agent_timeout_s`**: a task may size its own agent timeout -
  env `AF_AGENT_TIMEOUT_S` > task > `defaults.agent_timeout_s` > 3600.
- **Split hint**: two consecutive turn-cap deaths tag the task
  `[split? max_turns hit twice - consider deps]` on the board and in the
  postmortem.
- **Attempt-branch lifecycle (SI-PRUNE)**: after a successful merge the
  attempt branch `tf/<id>` is deleted best-effort; `af clean --all`
  additionally sweeps FINISHED campaigns' branches across every configured
  repo (keep rule: tasks `Running` in ANY nearby campaign state dir;
  `--dry-run` lists first).
- **Silent-gate diagnostics (SI-SILENT-GATE)**: a gate that produced no
  output now appends the VERBATIM accept command to the failure reason, so
  the receipt, retry prompt and postmortem show the command that was
  actually run. Config load warns (non-blocking) when a plain bash accept
  contains launcher template tokens or ends in a quiet grep. Verdict
  semantics untouched.
- **Base visibility (SI-BASE-STATUS)**: `af status` grew a `BASE` column
  naming each task's base branch per repo and tags `[base not adv]` when the
  task's latest merge commit is conclusively NOT an ancestor of the base
  tip; the postmortem prints the same ancestry check.

## [0.7.2] - 2026-12-13

### Added

- **Per-attempt scratch home for agents**: the builtin harness's tool calls
  and spawned CLI agents run with `HOME` pointing at a per-attempt directory
  under the state dir, removed with the attempt. The env allowlist withholds
  variables; the scratch home withholds the filesystem the agent could
  otherwise read through the orchestrator's real home (SSH keys, cloud
  credentials, other campaigns' state). `AF_AGENT_HOME=orchestrator` opts
  out, logged on every attempt that uses it.
- **Sandbox-wrapper preflight**: `af run` refuses to start (exit 2, naming
  the wrapper) when `AF_SANDBOX_CMD` names a program that is not executable
  on PATH — a declared wrapper that is not installed contains nothing.

### Changed

- **The remote trust boundary is documented** where remote workers are
  described (worker schema, arc42 §8.8.1): the env allowlist does not cross
  ssh, and the remote session's containment is the wrapper's responsibility.
## [0.7.1] - 2026-12-13

### Added

- **`skills/af-deploy`**: the release-and-rollout runbook as a project skill —
  version bump, the per-platform builds, the ansible fleet rollout, the
  public-port recipe, and the traps that have each burned a real cycle (a build
  script printing `OK` while shipping a stale binary, user-level `af` shadows
  the playbook does not replace, the Mac's architecture being assumed wrong,
  `diff.noprefix` breaking `git apply`, the public repo carrying synced specs
  rather than active changes, an unimplemented requirement archived as a spec
  the code does not honour). The process only — the fleet inventory and build
  host stay in the operator's private repository (ADR-8).

## [0.7.0] - 2026-12-13

### Added

- **Kept work is resumed, not re-derived**: a turn-cap continuation and the
  attempt that replaces an interrupted one are cut at the archived branch of
  the earlier attempt whenever the task's current scope covers it, so the
  paid commits are in the worktree from the first second. Scope is decided by
  the same matcher pre-dispatch reuse uses, and never by the acceptance gate.
- **The retry prompt names the kept work**: a new section says whether the
  work is already in the worktree (with the archive it was cut from) or has
  to be restored (with the branch name and the `git cherry-pick` /
  `git checkout … -- .` forms). Templates without the placeholder still get
  it appended.
- **Interrupted work survives an orchestrator exit**: startup heal archives
  the committed work of a stale `running` attempt before clearing its
  worktree and branch, and the `interrupted` receipt names the branch.
- **Budget credits for failures that produced no verdict**: a gate that could
  not evaluate the work (host fault, or the accept timeout) and the first two
  interruptions of a task each raise the attempt ceiling by one, capped at two
  per task. Attempt numbers stay monotonic — a credit never renumbers or
  refunds an attempt — so a crash loop and a permanently broken host both
  still converge.
- **`defaults.assume_price_per_mtok_usd`** and **`defaults.require_cost_basis`**
  in `workers.json`: a campaign-wide price fills a worker that declares no
  cost basis of its own (never outranking one), and `require_cost_basis`
  turns a basis-less enabled worker into a load-time error. `af cost` marks
  an assumed basis as assumed.

### Changed

- **Acceptance-gate failures are classified by the gate's own evidence**:
  a host fault in the gate's output, an exit status the gate binary could not
  produce by rejecting work (126, 127, 128+), or no exit status at all is
  `infra`; a gate that ran and rejected the work stays `agent` whatever it
  printed — including a silent `(gate produced no output; exit 1)`. The 22
  infrastructure signals no longer match against the gate's output tail,
  which is how a real verdict used to be reclassified.
- **`defaults.agent_timeout_s` is live**: `AF_AGENT_TIMEOUT_S` > the campaign
  file > `3600`. Previously the environment was the only source, so a
  campaign that sized the limit in `workers.json` silently got the default.
- **The status board tags `[infra]`** on a task whose latest failure is
  infrastructure-classified, through the same classifier the receipts use.
- **`af <subcommand> --help` prints the usage and exits 0** without loading a
  config; an unknown subcommand keeps its error.
- **`af run --dry-run` prints the limits** (`max_parallel`,
  `agent_timeout_s`) the campaign actually got.


## [0.6.0] - 2026-12-12

### Added

- **run-hygiene behaviors** keep campaigns healthy across failures and
  leftover state:
  - **Stale-run reconciliation**: `af run` startup and `af status` /
    `af api status --json` probe the pid file; a dead orchestrator
    reconciles tasks stuck in `running` (re-dispatched when budget allows,
    else marked `failed` with `previous run interrupted (no pid <N>)`) and
    `af status` warns with the pid and the stuck-task count.
  - **`af clean --all`**: sweeps finished campaign state dirs (no live
    pid, all tasks terminal) into `<campaign home>/trash/`, salvaging dirty
    worktree files to `trash/salvage/<dir>/<relpath>`, and removes stale
    `/tmp/<campaign>-launch.pid` files naming dead processes.
  - **Launch preflight**: `af run` refuses to start when a configured
    repo's merge target is dirty, a task references a repo missing from
    `repos.json` (with no default to serve it), or
    `AF_STATE_DIR`/`AF_REPO_DIR` are relative; `--allow-dirty-base`
    downgrades the dirty-base check to a warning.
  - **Turn-cap continuation**: a turn-capped attempt with committed,
    healthy work gets at most one continuation attempt carrying the prior
    transcript tail (`previous-attempt-context`, last ≤ 50 turns) — still
    gated and still consuming a retry attempt; per-worker opt-out via
    `"continuation": false`.
  - **Merge-conflict auto-retry**: a conflicting merge of a gate-passing
    attempt gets exactly one rebase-onto-target-head + gate re-run before
    the attempt is judged failed; success retries the merge, and the
    receipt journals a `merge_retry` phase.
- **Evidence export** makes the ledger attributable and consumable —
  receipt provenance, stable JSON Lines export, per-task evidence pack:
  - **Receipt provenance**: every receipt written from now on carries
    `receipt_version` (1; legacy receipts load unchanged as 0),
    `af_version` (exactly what `af --version` prints), `base_commit` (the
    merge-target commit the attempt branch was cut from, taken before the
    merge), `commit` (the merge commit `worktree::merge` now returns) and
    `gate` (`exit_code` plus the lowercase-hex `sha256` and byte length of
    the gate's combined output — the stream whose tail a failed receipt's
    `error` carries). All fields are optional with serde defaults, so
    ledger arithmetic and the `af cost` text report are byte-identical.
  - **`af cost --export PATH`**: writes the receipts the `--task`,
    `--last` and `--since` filters select as schema-v1 JSON Lines — one
    complete JSON object per receipt, pinned key order, deterministic —
    to `PATH` (replaced atomically); `-` writes the records to standard
    output and the summary line to stderr. Torn receipts print the same
    `warning:` line as the text report and never block the export.
  - **`af evidence --task ID [--out PATH]`**: emits exactly one JSON
    document — the task's declaration, its receipts as schema-v1 records,
    the decision- and director-journal records naming it, and the git
    facts of its merge (`base_commit`, `commit` and the `git diff --stat`
    between them). A missing or unreadable source degrades to an empty
    part of the pack, never to an error; an unknown id exits non-zero
    naming it, and `--out` replaces the file atomically.

### Fixed

- **Merge target pinned per attempt (#5)**: a `repos.json` entry may pin a
  base branch (`{"path": "/abs/repo", "branch": "main"}`); the string form
  still pins nothing. An attempt is cut from and merged onto that branch
  only — the checkout's ambient HEAD no longer decides where work lands.
  An unpinned repository records the branch it observed at worktree
  creation and refuses to merge once the checkout has moved off it. The
  dispatch pre-flight parks a pinned task whose checkout is on another
  branch (`waiting: merge target on branch …`, no attempt spent) and
  resumes by itself once the checkout is back; the pin survives a restart.
- **A blocked merge parks the attempt instead of spending it (#5)**: when
  a gate-passing attempt cannot be merged for any reason other than a
  content conflict — dirty target, checkout on another branch, git
  refusing to overwrite untracked files, a hook refusal — the attempt is
  parked in phase `merge_blocked` with no receipt and no attempt spent;
  git's own message is in `last_error` and on the board. The loop retries
  only the merge (no agent, no gate) no earlier than `retry_delay_s`, and
  a restart resumes merge-only.
- **An already-satisfied base is done, not failed (#2, #1)**: a non-verify
  attempt that produced no change runs the acceptance gate in the
  untouched worktree — pass → `done` (never merged), fail → the attempt is
  spent. Before every dispatch the task's branch tip is compared with the
  base: a tip that is an ancestor of the base, or a task whose merge commit
  is already in the base, is `done` without an agent (heals a crash between
  merge and `done`); a branch with unlanded commits still dispatches.
- **A declined reuse names the gate's evidence (#6)**: when the
  pre-dispatch reuse gate rejects an archived branch, the run-log line
  reads `↺ <id> archived branch <branch> rejected: gate failed (exit
  <code>): <tail>` — the same bounded tail a failed attempt stores — and
  the task's `last_error` starts with `reuse rejected <branch>: gate exit
  <code>: <tail>`, so the next agent's prompt carries the reason too. A
  scope decline names the path; a silent gate is named as `no output`.
- **`af status` prints no validation warnings about its own synthetic
  display config (#4)**: the board renders exactly what the state dir
  records — no per-task "no acceptance gate" and no `_status` cost-basis
  warnings.

- **`scripts/dist` builds no longer ship stale binaries**: `build-x64.sh` /
  `build-arm64.sh` build from the local checkout (`git archive HEAD`), run
  inner shells with `-euo pipefail`, and are version-gated — they abort
  unless the binary reports the Cargo.toml version (checked on the aarch64
  build host for arm64).

## [0.5.2] - 2026-12-05

### Fixed
- All orchestrator git invocations pin `LC_ALL=C`. The worktree/merge
  classifiers match English substrings, so a localized-de locale
  orchestrator read git's localized status ("Bereite Arbeit …") as a fatal
  failure and burned a task's full attempt budget.

## [0.5.1] - 2026-12-05

### Added
- **Dispatch-preflight for worker credentials**: a worker with a declared
  `api_key_env` that is unset (or empty) in the orchestrator environment now
  fails the attempt instantly with `missing-env: worker '<x>' API key env
  '<VAR>' is not set` (infra-classified, no spend burned). Previously the
  missing header surfaced as an opaque provider 401 HTML page and whole
  attempts died at full price. `af validate` WARNs about it before launch,
  too.
- **`af-run.meta`**: `af run` records the resolved tasks/workers/repo paths in
  the state dir; `af status`/`af cost` read it back, so inspection works from
  any cwd without re-exporting launcher env (the old
  `read config/tasks.json: No such file` trap).
- **systemd launcher**: the round launcher script prefers `systemd-run
  --user` units (Linger=yes) over setsid, forwarding API keys via
  `--setenv`; a sequencer script queues a campaign until all other
  orchestrators have drained.

### Changed
- Task `deps` accepts a bare string as the one-element list (serde error
  `invalid type: string, expected a sequence` forced JSON round-trips on
  every hand-written campaign file).
- Task `context` array accepts `{path,url,file|name, why}` objects and
  flattens them to `"path — why"` lines; previously strings-only.

### Tests
- `deps_accepts_bare_string_and_array`, `context_accepts_object_entries_flattened`.

## [0.5.0] - 2026-11-29

### Added

- **Decision layer (ADR-18).** A campaign may declare a `decisions` block
  (`worker`, `apply_at` 0.9, `escalate_at` 0.45, `timeout_s` 10) in
  `tasks.json`. The decide worker is an ordinary `command` worker (ADR-1
  holds — `scripts/decide-shim.py` forwards one question + ≤5 options to a
  decide-server and prints the probability distribution); it is excluded
  from all task routing. It is consulted at two moments: **triage** of a
  failed attempt the deterministic rules leave undetermined (two bounded
  questions, `fault` and `next`; apply-band answers ride existing rails —
  re-arm, `cascade_top` escalation to the strongest cascade worker,
  immediate `give_up`, or a director consult with reason `triage`; an
  `infra_config` fault prints one campaign-wide warning per task), and a
  **pre-screen** in front of every director consult (an apply-band
  `proceed`/`declare_done`/`give_up` removes the consult; it can only ever
  remove, never add). Every answer falls in a confidence band; the defer
  band and every error or timeout take the pre-existing path unchanged —
  the decision layer fails open and never changes an exit code by itself.
  Every question is journaled to `<state>/decisions.jsonl`, each invocation
  leaves a zero-cost `__decide__` receipt (deciding time is visible in
  `af cost`), and the new `af decisions` command reports band counts, top
  answers, mean confidence, realized pass rates of applied triages, and
  flags an uncalibrated decide worker. A campaign without the block is
  byte-for-byte the previous behavior. New tests: `tests/e2e_decisions.rs`
  (scripted decide stub, offline), unit tests for bands, the decision
  table, journal and report; `tests/test_decide_shim.py` for the shim.

## [0.4.0] - 2026-11-29

### Added

- **Goal-directed campaigns and the director (ADR-17).** `config/tasks.json`
  may declare a top-level `goal` — `statement`, a `done` shell gate (run from
  the repo root once every in-scope task is done; exit 0 = exit `0`, a
  failing gate = new exit code `4`) and an optional `director` worker
  (`max_rounds` 8, `max_new_tasks` 20, `check_every_rounds` 0,
  `max_cost_usd`). The director is an ordinary worker entry consulted ONLY
  at decision points — deadlock, a task exhausting its retries, a green board
  whose done gate fails, the campaign's spend crossing a quarter of
  `max_cost_usd`, every `check_every_rounds` dispatch rounds — and answers
  with a JSON array of typed actions (`add_task`, `revise_task`,
  `retry_with_hint`, `spawn_subtask`, `request_budget`, `declare_done`,
  `give_up`). Actions are parsed tolerantly, validated by pure rules,
  applied through an atomic `tasks.json` rewrite (hot-reload picks them up;
  new work goes through the normal gate/scope/merge pipeline) and journaled
  to `<state dir>/director.jsonl` with `__director__` receipts; the limits
  belong to the campaign and survive restarts. No action can mark a task
  done, merge, or change the goal; the director never executes campaign
  tasks. `af run --no-director` disables it per run (done gate and exit
  codes stay), `--dry-run` prints the decision points without consulting,
  `af status [--json]` shows a `director:` line / object only when
  declared. New `src/director/` module (actions, prompt, journal, control),
  `harness::complete_once` for builtin directors, 24 unit + 14 offline E2E
  tests (`tests/e2e_director.rs`, scripted shell director).
- **`af campaign new|ls|rm|migrate`** — campaign homes outside the repo
  (`src/campaign.rs`, new `campaign` module). `new <name> [--repos FILE]`
  creates `$XDG_DATA_HOME/agentflow/campaigns/<name>/` atomically with an
  executable, location-independent `launch.sh` and config scaffolds;
  `ls [--json]` lists homes (name, task count, last activity); `rm <name>
  [--force]` removes home + state dir, refusing while a run holds the
  state lock and prompting `y/N` unless forced; `migrate <state-dir>
  [--name <name>]` moves a legacy `state-<name>/` dir (never deletes,
  copy+verify across filesystems) to `$XDG_STATE_HOME/agentflow/campaigns/
  <name>/`, copies the sibling launcher into the home as `legacy-launch.sh`
  with `AF_STATE_DIR` rewritten and replaces the root launcher with a
  delegate. 21 contract tests in `tests/contract_campaign.rs`.

### Changed

- **BREAKING — default state dir leaves the repo.** With `AF_STATE_DIR`
  unset, `af` wrote `./state` into the current directory; it now resolves
  `$XDG_STATE_HOME/agentflow/<repo-basename>/` (`XDG_STATE_HOME` unset →
  `~/.local/state`; `HOME` unset too → `./.af-state`; a relative XDG value
  is ignored). `<repo-basename>` is the last component of `AF_REPO_DIR`, or
  of the current directory when `AF_REPO_DIR` is unset. `AF_WORKTREE_ROOT`
  follows. **An explicit `AF_STATE_DIR` is honored exactly as before** (the
  legacy `TF_STATE_DIR` twin still pins and warns), so every launcher that
  pins the path is unaffected. `af run`/`af status` started from a git work
  tree that still holds legacy `state`/`state-*` entries print one hint line
  naming `af campaign migrate`. Tracked dogfood examples moved from
  `config/dogfood*.json` to `examples/dogfood/` (this repo ships the
  publishable subset); `IMPROVEMENT_TRACKING.md` moved to `docs/campaigns/`.

### Fixed

- **Same-second receipts keep their append order.** Receipts written within
  one second sort by their file name, whose sub-second part was not
  zero-padded: `…-50000000x.json` sorted after `…-123456789x.json`, so
  `af cost`'s latest entry, `af status --json` verdicts and the director's
  spend accounting could read the wrong receipt. New names pad the nanos to
  nine digits and loading normalizes old names the same way.

## [0.3.0] - 2026-11-28

### Added

- **Worker memory & MCP tools** (`"mcp"` worker field, tri-state): absent =
  legacy byte-for-byte; `false` = explicit off (`--no-mcp` appended for
  `cli: "pi"` only); `true` = builtin workers gain native pi-memory tools
  (`memory_search`/`memory_store`/`memory_stats` on the shared
  `~/.pi/agent/memory/experiences.json` store, append-only, corrupt store
  degrades to empty) and MCP stdio clients (pi-compatible `mcp.json`
  discovery via `AF_MCP_JSON`, tools as `mcp__<server>__<tool>`, per-attempt
  child lifecycle, dead server = error result). New modules `src/memory.rs`,
  `src/mcp.rs`, test fixture `mcp_stub`.
- Prompt context: `{{ATTEMPT}}`/`{{MAX_ATTEMPTS}}` attempt facts,
  `{{#CONFLICT}}` rebase guidance section (renders only on a merge-conflict
  retry), `{{#MEMORY}}` capability section (only for `mcp: true` workers);
  shipped `prompts/worker.md` rewritten with tightened boilerplate.
- `AF_MCP_JSON` env override for MCP config discovery.

### Changed

- README: hero concept diagram (`docs/diagrams/hero.svg`) now heads the page;
  test counts refreshed to the measured 544 (unit 276 / integration 75 /
  contract 73 / E2E 116 / spec traceability 4), measured coverage 95.69%,
  prebuilt-binary snippet points at the v0.2.0 release assets, and
  `examples/simple` links back to the main README.

## [0.2.0] - 2026-11-27

### Added

- **Run module split** — `src/run.rs` factored into `src/run/` (`mod`, `cost`,
  `dry_run`, `loop`, `recover`, `results`, `reuse`, `status`); behavior unchanged.
- **Usable model list** — `docs/workers.md` (PROVEN / CONDITIONAL / EXCLUDED with
  one evidence line per model) plus `KNOWN_PROBLEM_MODELS` in `src/config.rs`:
  `af validate` now warns (never blocks) when an enabled worker uses an
  excluded model id; `max_in_flight` documented (mistral 2 lanes, glm-5.2-awq
  serialized).

### Fixed

- **Failure receipts carry the agent's own diagnosis.** A CLI worker that
  exits non-zero with no committed work now records `agent exited NonZero
  (code 1); last output: <cause line>` — the first output line that names an
  infra signal (CLIs print the cause first, then remediation hints and a
  docs path), else the last line — and a worker that wrote nothing records
  `agent produced no output (exit N) after Ts`. `classify_failure` learns the
  vocabulary agents actually emit (`aborted`, `api key`, `not found for
  provider`, `429`, `503`, `rate limit`, `overloaded`, `socket`, `eof`,
  `reset by peer`, `dns`, `empty response`, `no output`), so transport and
  configuration faults classify as `infra` and no longer lower worker trust.
  Re-running the classifier over the archived port-1000 receipts
  (240 receipts; 190 `agent` / 38 `infra` as recorded) moves **168 → infra**
  (22 `agent` / 206 `infra`). The 164 identical 5-second deaths behind it
  were a misconfigured provider (`No API key found for openai.`), invisible
  for a day behind `code 1`.
- **`af` never merges into a dirty checkout.** `worktree::merge` pre-flights
  the merge target and refuses with `merge target is dirty (<path>); commit
  or stash before af merges` — nothing runs, the operator's tree is untouched,
  the attempt branch is kept for `af recover`. The dispatch loop parks a
  task whose merge target is dirty (no receipt, no attempt spent; logged
  once; `af status` shows `waiting: merge target dirty (<path>)`) and
  resumes automatically once the checkout is clean.

## [0.1.1] - 2026-11-09

### Added

- Add `docs/recipes.md` — campaign recipes cookbook with ready-to-run orchestration patterns.
- Add `docs/troubleshooting.md` — guide to common failure modes and their remedies.
- Add `docs/quickstart.md` — expanded five-minute walkthrough from install to first merged campaign.
- Add `CONTRIBUTING.md` — contributor guide covering build, test, coverage, and openspec workflow.
- Add `docs/diagrams/campaign-flow.md` — mermaid diagram of the campaign lifecycle.
- Add README mermaid pipeline flowchart and a `## Campaign monitoring` cheat-sheet section.
- Add `examples/simple/` — a complete minimal example campaign (`tasks.json`, `workers.json`, README).
- Add ADR-16 (code-graph-assisted task scoping) to `docs/arc42/09-architecture-decisions.md`.
- Add module-map declaration plus an `af validate` call-connected scope warning.
- Add transcript edge-case test coverage.
- Add worker cost-basis documentation.
- Add tag-triggered release workflow: x64 native + arm64 cross builds, tarballs + `SHA256SUMS`, release notes from this changelog.

### Fixed

- Fix `Config` test initializers missing the new `module_map` field (merge gap between `mm-config` and pre-existing tests).
- Fix `scripts/dist/` shallow clones fetching no tags (version fell back to bare `0.1.0`); dist builds are now produced by the release workflow.

## [0.1.0] - 2026-11-07

### Added

- **Parallel orchestration** — `af run` dispatches declarative tasks
  (`tasks.json`) to OpenAI-compatible workers in isolated git worktrees,
  one branch per task.
- **Exact acceptance gates** — every task carries an `accept` command that
  must exit `0` inside its worktree before a branch is considered for merge.
- **Automatic merge and archival** — a passing gate merges the branch into
  the base automatically; every failure path (stall, timeout, non-zero agent
  exit, scope violation, merge conflict, interruption) archives the branch
  as `<branch>-rejected-<ts>` instead of destroying paid-for work.
- **UCB1 trust routing** — workers are selected by UCB1 trust scoring, with
  a per-worker receipt after every attempt and an `af cost` ledger tracking
  spend, waste, and per-worker trust across campaigns.
- **Dependency DAG with contention avoidance** — tasks declare dependencies
  and scopes; tasks whose scope globs overlap are never dispatched at the
  same time.
- **Retry with failure memory** — a failed attempt retries up to
  `max_attempts`, and the retry prompt lists the earlier failures so the
  agent does not repeat them.
- **Multi-repo campaigns** — `repos.json` maps repository names to paths, so
  one campaign can span several repos with per-repo worktree, branch, and
  merge targets.
- **Builtin in-process agent harness** — the `cli: builtin` worker runs the
  agent loop in-process, no external agent CLI required.
- **Campaign budgets** — spend ceilings via `AF_MAX_WALL_CLOCK_S` (seconds)
  and `AF_MAX_TOKENS` (tokens), `0` = unlimited.
- **Branch recovery** — `af recover` re-checks and lands archived branch
  work; the next `af run` can also reuse archived branches from the same
  run without paying an agent twice.
- **Sandbox seam** — `AF_SANDBOX_CMD` prepends a sandbox command (e.g.
  `firejail --net=none`) to the agent argv.

### Changed

- N/A — initial release.

### Fixed

- N/A — initial release.

[unreleased]: https://github.com/tobias-weiss-ai-xr/agentflow-public/compare/v0.7.2...HEAD
[0.7.2]: https://github.com/tobias-weiss-ai-xr/agentflow-public/releases/tag/v0.7.2
[0.7.1]: https://github.com/tobias-weiss-ai-xr/agentflow-public/releases/tag/v0.7.1
[0.7.0]: https://github.com/tobias-weiss-ai-xr/agentflow-public/releases/tag/v0.7.0
[0.5.2]: https://github.com/tobias-weiss-ai-xr/agentflow-public/releases/tag/v0.5.2
[0.5.1]: https://github.com/tobias-weiss-ai-xr/agentflow-public/releases/tag/v0.5.1
[0.4.0]: https://github.com/tobias-weiss-ai-xr/agentflow-public/releases/tag/v0.4.0
[0.3.0]: https://github.com/tobias-weiss-ai-xr/agentflow-public/releases/tag/v0.3.0
[0.2.0]: https://github.com/tobias-weiss-ai-xr/agentflow-public/releases/tag/v0.2.0
[0.1.1]: https://github.com/tobias-weiss-ai-xr/agentflow-public/releases/tag/v0.1.1
[0.1.0]: https://github.com/tobias-weiss-ai-xr/agentflow-public/releases/tag/v0.1.0
