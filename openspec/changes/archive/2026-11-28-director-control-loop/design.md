# Design: director-control-loop

## Context

See proposal.md — Why. The relevant current state:

- `run_loop` (`src/run/loop.rs`) is a single synchronous loop with three
  terminal exits — `return 0` (all in-scope tasks done), `return 2`
  (deadlock: nothing in flight and nothing ready), `return 3` (budget) — and
  a per-round dispatch phase. Between rounds it hot-reloads `tasks.json` /
  `workers.json` when their mtime changes (`cfg_files_mtime`), degrading to
  the last good config on a parse failure.
- A task becomes `Failed` in `reap()` when `attempts >= max_attempts` or on a
  repeated identical gate failure. Retry prompts already render earlier
  failures and the task `context` (`render_prompt`).
- The builtin harness (`src/harness.rs`, ADR-14) is a tool loop over a private
  `chat_once(agent, url, key, model, messages)`; CLI workers are a subprocess
  `-p @prompt` handoff whose stdout is the transcript.
- Accept gates run via `gate::run_accept(cmd, cwd, env, timeout, replay)` with
  the ADR-10 environment discipline.
- State is an atomic-write JSON store plus an append-only receipts dir
  (`src/state.rs`, ADR-3).
- Constraints that bind: ADR-1/ADR-14 (no new provider path; LLM access only
  through a worker), ADR-2 (one process, `thread::scope`), ADR-3 (greppable
  atomic state), ADR-5 (spec → contract → test; offline tests only), and the
  coverage floor (raise-only).

## Goals / Non-Goals

**Goals**

- A director consultation that is a *pure function of campaign state +
  response* wherever possible, so the state machine is unit-testable with
  scripted responses and zero network.
- Zero behavior change when no `goal` is declared (verified by the existing
  suite, not by inspection).
- Every director-caused mutation of the campaign to be (a) validated, (b)
  journaled, (c) routed through an existing, already-tested pipeline
  (hot-reload, DAG, accept gate, merge).
- Bounded cost: the director is invoked at decision points only, with hard
  counters.

**Non-Goals**

- Streaming/partial director responses, tool use by the director (it answers
  one prompt with one JSON document; it has no tools in this change).
- Director-initiated merges, task completion, or goal edits — by spec.
- A new CLI subcommand for the director; it is a mode of `af run`.

## Decisions

### D1. The director is a worker; af speaks to it through the worker's existing transport

The `goal.director.worker` names a `workers.json` entry. Consultation = render
a prompt → send it to that worker → take the text answer.

- **Builtin worker** (`cli: "builtin"`): a new `pub(crate) fn complete_once(worker, st, system, user) -> Result<String, String>` in `harness.rs` wraps the existing `chat_once` with **no tools** and `max_tokens`-bounded output. No tool loop, no worktree.
- **CLI worker**: the existing `spawn_argv`/`command_argv` subprocess path with a rendered prompt file and a scratch cwd (the state dir), capturing stdout as the answer. The transcript is *not* parsed for tool calls.

*Why:* honors ADR-1 and ADR-14 exactly; reuses env allowlist, `api_key_env`, timeouts, cost capture (tokens → receipts under a synthetic task id `director`), the `mcp` field, and the usable-model-list warning. *Alternative rejected:* a dedicated provider config for the director — would be a second LLM code path and a new secret surface, against ADR-1.

### D2. Actions are a closed, validated enum; application is separate from parsing

`src/director/actions.rs` defines `enum Action { AddTask(NewTask), ReviseTask { id, patch }, RetryWithHint { id, hint }, SpawnSubtask(NewTask), RequestBudget { .. }, DeclareDone, GiveUp { reason } }` with:

1. `parse(&str) -> (Vec<Action>, Vec<Ignored>)` — tolerant: extracts the first JSON array in the answer (directors wrap JSON in prose or ```fences), drops unknown kinds/fields with reasons.
2. `validate(&Action, &Config, &Budget) -> Result<(), Reason>` — pure; checks ids, scopes, protected fields, budgets.
3. `apply(&Action, &mut Config, &mut Store, &Settings) -> Result<Applied, Reason>` — the only side-effecting step.

*Why:* the spec demands "invalid entries ignored, never fatal" and "validated before they take effect"; separating parse/validate/apply makes each layer a table-driven unit test. *Alternative rejected:* serde-denied-anyhow strict parsing — one stray field from a model would discard a whole useful response.

### D3. New tasks are written to `tasks.json` and picked up by the existing hot-reload

`add_task`/`spawn_subtask`/`revise_task` rewrite `Settings.tasks_file`: parse as `TasksFile` (so `_meta` and `module_map` survive), mutate, serialize with the repo's existing pretty-printing, atomic temp+rename (same helper as `state.rs`). The next round's mtime check reloads it; if the reload fails to parse, the loop already degrades to the last good config with a warning — which is the correct failure mode for a director that wrote something unloadable (it will be visible, and the next consultation can be told).

Director-added tasks carry `context` prefixed with `director: round N, reason <r>` so their receipts are attributable, and their ids are forced into a `dir-` namespace when `spawn_subtask` supplies no id.

*Why:* zero new scheduling code; the DAG, scope enforcement, gate, and merge all apply unchanged. *Alternative rejected:* an in-memory task overlay — would create a second task source that `af status`/`af validate` cannot see and that dies with the process.

### D4. The control loop is a small explicit state machine inside `run_loop`, not a new loop

Three terminal sites become *decision points*:

| Site today | With a director |
|---|---|
| `all_done` → `return 0` | run done gate; pass → `0`; fail → consult(`goal_unmet`); if new work → continue; else `return 4` |
| nothing in flight & nothing ready → `return 2` | consult(`deadlock`); if new work → continue; else `return 2` |
| task transitions to `Failed` in `reap` | mark `pending_consult = Some(task)`; consult at the top of the next round with reason `task_failed` |
| cost fraction crossed (D5) | consult(`budget`) |

A `DirectorState { rounds_used, tasks_added, spent_micros, journal }` lives beside `cfg` in `run_loop`. A helper `fn consult(reason, ctx) -> Option<WorkAdded>` returns whether the response created schedulable work. The `check_every_rounds` trigger is a counter check at the top of the round.

*Why:* keeps `run_loop` the single source of truth for termination (the exit-code contract is spec'd), and keeps the director code out of the hot dispatch path. *Alternative rejected:* a wrapper loop that re-invokes `run_loop` — would re-acquire the state lock and re-run self-heal, and `--task` scoping would leak between iterations.

### D5. Cost capture and budget fractions

Consultations run under a synthetic task id `__director__` so the existing receipt/ledger machinery records tokens and `cost_micros`; `DirectorState.spent_micros` sums those receipts. `max_cost_usd` compares against that sum. Budget-fraction triggers fire at each multiple of `max_cost_usd / 4` (and never when `max_cost_usd` is unset). The director's spend counts toward the campaign's global ceilings (`AF_MAX_TOKENS`, wall-clock) — autonomy is never free.

### D6. Done gate execution

`goal.done` runs through `gate::run_accept` with the same env discipline and timeout as accept gates, `cwd = AF_REPO_DIR` on the base branch, only when nothing is in flight. Its output tail is kept in `DirectorState` for the next prompt and for the exit-`4` message. It is re-run after any round that completed new work. A `goal.done` that cannot be parsed as non-empty text is a `validate` error (spec).

### D7. `retry_with_hint` re-arms via state, with a hard ceiling

The action sets the task's state back to `Ready` with `attempts = max_attempts` kept, plus a per-task `hint_budget` counter in `run-state.json` allowing up to `max_attempts` more attempts (i.e. `2 ×` total, as spec'd). The hint is appended to the rendered prompt's context for subsequent attempts of that task. A second `retry_with_hint` on the same task after the ceiling is ignored with `retry_budget`.

### D8. Journal format

`<state>/director.jsonl`, one object per consultation:
`{ "ts", "round", "reason", "request_summary": {...}, "response": "<raw>", "actions": [{"kind","applied","reason","detail"}], "cost_micros", "duration_s" }`.
Append + fsync, never rewritten. `af api status --json` derives its `director` object by reading the journal's records (cheap: ≤ `max_rounds` lines).

## Risks / Trade-offs

- **[Director writes a tasks.json the loop cannot parse]** → atomic write + the existing last-good-config fallback with a warning; the next consultation's request includes "your previous write failed to load: <error>". Validate the serialized file by re-parsing it *before* the rename.
- **[Director loops: adds a task, it fails, adds the same task]** → ids must be unique (`add_task` with an existing id is ignored), `max_rounds` and `max_new_tasks` bound the damage, and the request lists prior actions so the prompt can say "do not repeat".
- **[Exit code `4` surprises existing callers]** → only reachable when `goal.done` is declared; documented in the README exit-code table and CHANGELOG as a behavior addition, not a change.
- **[Director worker shares the fleet with task workers → contention]** → consultations are rare and short; a busy worker is waited on like any task. Documented; not optimized in this change.
- **[`--task` scoping vs director-added tasks]** → director-added tasks are **out of scope** under `--task` (the in-scope set is fixed at start), so a scoped re-run can never balloon into a new campaign. Stated in the prompt and the README.
- **[Coverage floor]** → every new module lands with unit tests in the same PR; the contract test uses the existing `example_agent` stub scripted through its env-driven fixture mode, so no network.
- **[Silent autonomy]** → every consultation prints one line (`◆ director round 2 (deadlock): +1 task, 1 ignored`) and the journal is the audit trail.

## Migration Plan

1. Land behind the opt-in `goal` block; no existing config changes behavior (release note states this).
2. README gains a "Goal-directed campaigns (director)" section + exit-code table row; arc42 05/06 gain the `director` building block and the decision-point sequence; ADR-17 added to 09.
3. Rollback: remove the `goal` block from `tasks.json`; `director.jsonl` is inert.

## Open Questions

- Whether `declare_done` should also short-circuit remaining non-critical tasks (currently spec'd as: it only *ends director involvement*; the done gate still decides). Can be revisited without touching the action protocol.
