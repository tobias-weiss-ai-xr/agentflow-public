# Tasks: director-control-loop

## 1. Config: goal block

- [x] 1.1 Add `Goal { statement, done, done_prose, director: Option<DirectorConfig> }` and `DirectorConfig { worker, max_rounds (default 8), max_new_tasks (default 20), max_cost_usd: Option<f64>, check_every_rounds (default 0) }` to `src/config.rs`; `TasksFile.goal: Option<Goal>`; expose `Config.goal`.
- [x] 1.2 Validate: `goal.statement` and `goal.done` required; `director.worker` must name an enabled worker; limits must be positive numbers; errors name the offending field (`goal.done`, `goal.director.max_rounds`, …). Absent goal ⇒ no change.
- [x] 1.3 Tests (contract_config.rs): absent goal no-op; goal without done rejected; unknown director worker rejected; negative limit rejected. `// spec:` markers for the four `config/campaign-goal-block` scenarios.
- [x] 1.4 README worker/campaign schema: document the `goal` block; `af validate` output.

## 2. Director action protocol (`src/director/actions.rs`)

- [x] 2.1 `enum Action` + per-kind payload structs; `parse(raw) -> Parsed { actions, ignored }` tolerant of prose/fenced JSON, unknown kinds, missing fields.
- [x] 2.2 `validate(action, cfg, budget, store) -> Result<(), Reason>` pure checks: unique id, non-empty scope, accept present unless manual, revise-only-allowed-fields, readonly never downgraded, target not done, retry ceiling, budget counters.
- [x] 2.3 `apply(action, &mut TasksFile, st) -> Result<Applied, Reason>`: atomic rewrite of `tasks.json` (parse → mutate → serialize → re-parse check → temp+rename), preserving `_meta`/`module_map`; `retry_with_hint` updates run-state (`Ready`, hint stored, `hint_budget`).
- [x] 2.4 Unit tests for parse (malformed, partial, fenced), validate (each ignore reason), apply (file round-trips, `_meta` preserved, unloadable write refused).

## 3. Director transport (`src/director/prompt.rs`, `harness::complete_once`)

- [x] 3.1 `harness::complete_once(worker, st, system, user) -> Result<String, String>`: no tools, bounded tokens, reuses `chat_once`, env allowlist, timeouts.
- [x] 3.2 CLI path: render prompt to `<state>/prompts/director-<round>.md`, run via `spawn_argv`/`command_argv` with cwd = state dir, capture stdout.
- [x] 3.3 `build_request(goal, cfg, status, done_output, budget, prior_actions, reason, memory) -> String` with the fixed "answer with a JSON array of actions" instruction; memory section only when `worker.mcp == Some(true)`.
- [x] 3.4 Tests: prompt contains reason, blocked/failed task ids + first error line, budget numbers; no memory section without `mcp: true`.

## 4. Journal + status (`src/director/journal.rs`)

- [x] 4.1 Append-only `director.jsonl` record type; `append()` with fsync; `read_all()` tolerant of a truncated last line.
- [x] 4.2 `af status` director line; `af api status --json` `director` object only when declared.
- [x] 4.3 Tests: journal round-trip, ignored action recorded with reason; status JSON has no `director` key without a director.

## 5. Control loop (`src/director/mod.rs` + hooks in `src/run/loop.rs`)

- [x] 5.1 `DirectorState` and `should_consult(...)`/`consult(...)`; decision points: `deadlock`, `task_failed`, `goal_unmet`, `budget`, `check_every_rounds`.
- [x] 5.2 Done gate via `gate::run_accept` on `AF_REPO_DIR`, run when all in-scope tasks done and nothing in flight; re-run after new work completes; output tail kept for prompt + exit message.
- [x] 5.3 Wire terminal sites: `all_done` → done gate → `0` / consult / `4`; deadlock → consult → continue or `2`; `Failed` transition → pending consult; cost fraction → consult.
- [x] 5.4 `--no-director` flag (skips consultations, keeps done gate + exit codes); `--dry-run` prints director + decision points without contacting the worker.
- [x] 5.5 Unit tests for the state machine (budget exhaustion → `rounds_exhausted`, no consultation while progressing, `give_up` resolution, done-gate pass/fail paths) — in-process via the pure `Eval::evaluate` + a `Control` over temp journals; transport tests use the scripted shell director (6.1) rather than an injected responder.

## 6. Stub + end-to-end tests

- [x] 6.1 Scripted director stub — implemented as a shell **command worker** (`"command": "sh <state>/director.sh {prompt}"`, `EnvMode::Inherit`) that prints line N of `director-answers.txt` and logs each call, instead of a new `example_agent` knob; no stub change needed.
- [x] 6.2 `tests/e2e_director.rs` (offline, in-process `run_loop`, 14 tests): (a) green board + failing done gate + director `give_up` ⇒ exit 4; (b) director adds a task whose gate produces the missing file ⇒ done gate passes ⇒ exit 0; (c) illegal `revise_task` (readonly downgrade) ⇒ ignored + journaled; (d) `max_rounds: 1` ⇒ second decision point not consulted; (e) `--no-director` ⇒ exit 4, journal untouched; (f) deadlock + director adds unblocking task ⇒ continues; (g) malformed response ⇒ ignored, run continues.
- [x] 6.3 E2E regression: campaign without `goal` ⇒ identical exit codes/prompts/state files as before (existing suite must pass unchanged).

## 7. Docs, ADR, spec traceability

- [x] 7.1 README: "Goal-directed campaigns (director)" section, `goal` schema, exit-code table row `4`, `--no-director`, journal location, limits, and the authority boundary.
- [x] 7.2 arc42 05 (building block: `director` module + deps) and 06 (runtime: decision-point sequence diagram).
- [x] 7.3 ADR-17 in `docs/arc42/09-architecture-decisions.md`: "Director is advisory and gate-checked"; annotate ADR-6 v2 list.
- [x] 7.4 CHANGELOG `[Unreleased] → Added`.
- [x] 7.5 `// spec:` markers on every verifying test for all scenarios in `director`, `config/campaign-goal-block`, `cli` (2 new), `scheduling` (2 new); `tests/spec_traceability.rs` green.
- [x] 7.6 Gates: `cargo test`, `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `./scripts/coverage-gate.sh` (floor raise-only), `openspec validate --all --strict`.
