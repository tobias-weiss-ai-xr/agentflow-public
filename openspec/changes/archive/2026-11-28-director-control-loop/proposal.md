# Proposal: director-control-loop (optional autonomy: a control model that keeps a campaign working toward the goal)

## Why

`af run` is a **fixed-worklist** orchestrator: it executes the tasks an operator
wrote, retries them within budget, and stops when they are done, deadlocked,
or out of budget. That is the right contract for a well-specified campaign, but
it means a human is the control loop for everything the worklist did not
anticipate: a task whose acceptance reveals a missing prerequisite, a failure
whose real fix lives in a *different* task, a campaign whose individual tasks
all pass while the overall goal is still unmet. Today those cases surface as
`exit 2` (deadlock) or a green board with an unmet goal, and the operator
reads receipts, edits `tasks.json`, and relaunches by hand.

This change makes that control loop **optional and automatable**: a campaign
may declare a `goal` plus a machine-checkable `done` gate and opt into a
**director** — a control model, configured as an ordinary af *worker*, that is
consulted only at decision points and may only emit typed, gate-checked
actions. The orchestrator stays deterministic and thin (ADR-1, ADR-6 listed
this class of capability as a v2 candidate); the director never writes code,
never bypasses an accept gate, and never merges.

## What Changes

- **Campaign goal contract (new `goal` block in `tasks.json`).** An optional
  top-level object: `statement` (free text), `done` (a shell command that
  must exit `0` for the campaign to count as achieved — the *done gate*),
  `done_prose` (human checklist rendered into prompts), and `director`
  (opt-in, see below). Absent ⇒ behavior is byte-for-byte today's.
- **Director opt-in.** `goal.director = { "worker": "<worker-name>", "max_rounds": N, "max_new_tasks": N, "max_cost_usd": X }`. The named worker is an ordinary `workers.json` entry (CLI or `builtin`, ADR-1/ADR-14) — no new provider path. Unset ⇒ no director, even with a `goal`.
- **Typed action protocol.** The director answers a decision request with a JSON array of actions: `add_task`, `revise_task`, `retry_with_hint`, `spawn_subtask`, `request_budget`, `declare_done`, `give_up`. Anything malformed, unknown, or out of budget is **ignored with a logged reason** — never fatal. The director cannot edit `goal.done` (it cannot move its own goalposts).
- **Deterministic control loop in Rust.** `af run` gains a director round that runs ONLY at decision points: (a) deadlock detected, (b) a task exhausted retries, (c) all tasks done but the done gate fails, (d) a cost/budget fraction crossed, (e) every `N` rounds. The loop skeleton is a pure state machine testable offline with the stub agent.
- **New exit-code semantics when `goal.done` is declared.** `0` = done gate passes; `4` = done gate fails after the director gave up or exhausted its rounds; existing `0/2/3` otherwise unchanged. Exit codes `2` (deadlock) is only reported *after* the director had its chance to unblock.
- **Director actions ride existing rails.** `add_task`/`spawn_subtask` write to the campaign's `tasks.json` via the existing mtime hot-reload (`lifecycle` "Dispatch rounds read the current task config"); added tasks pass `af validate`, the DAG, the accept gate, and the merge exactly like hand-written tasks. `revise_task` may change `scope`, `accept`, `acceptance_prose`, `context`, `priority` — never `id`, `deps` removal, or `readonly` downgrade. `retry_with_hint` re-arms a task's attempts with an extra prompt hint (counted against `max_attempts` × 2).
- **Audit trail.** Every director consultation (request, response, actions applied/ignored with reasons) is appended to `<state>/director.jsonl` (ADR-3: append-only, greppable) and summarized by `af status` / `af api status --json` (`director` object).
- **`--dry-run` and `--no-director`.** Dry-run prints what the director *would* be asked. `af run --no-director` disables the director for one run (goal + done gate still apply).
- **Prompt context.** Director prompts include the goal, done-gate output, per-task receipt summaries, and — when the director worker has `mcp: true` — memory-search results over the campaign's project (the capability that just shipped in `worker-context-memory-mcp`).

## Capabilities

### New Capabilities
- `director`: the campaign goal contract, director opt-in config, decision-point triggers, the typed action protocol and its validation/budget rules, the control-loop state machine, director audit trail, and the new exit-code contract.

### Modified Capabilities
- `config`: `tasks.json` gains the optional top-level `goal` block (schema, validation, and the rule that an invalid block is a hard `validate` error while an absent one changes nothing).
- `cli`: `af run` gains `--no-director`; `af status`/`af api status --json` gain the director summary; `af validate` reports goal/director problems.
- `scheduling`: "Deadlock detection" gains the rule that a declared director is consulted before exit `2` is final.

## Impact

- **Code:** new `src/director/` module (`mod.rs` loop + state machine, `actions.rs` typed protocol + validation, `prompt.rs`, `journal.rs`); `src/config.rs` (`Goal`, `DirectorConfig`, validation); `src/run/loop.rs` (decision-point hooks, exit-code 4); `src/main.rs` (flag, status output); `src/state.rs` (director journal location).
- **Behavioral compatibility:** everything is opt-in. Without a `goal` block the loop, exit codes, prompts, and state files are unchanged (verified by the existing suite).
- **ADR:** new **ADR-17 — Director is advisory and gate-checked** (records the authority boundary and why the director cannot modify `goal.done`); ADR-6's v2-candidates list is annotated, not reversed.
- **Docs:** README (goal block, director section, exit-code table), arc42 05/06 (building block + runtime view), CHANGELOG.
- **Tests:** unit (state machine, action validation, budget math), contract (`tests/contract_director.rs` with a scripted stub director: offline, no network), E2E (campaign with goal + stub director reaches exit 0; director tries an illegal action ⇒ ignored + journaled).
- **Out of scope (explicitly):** director-modified goal criteria, parallel directors, director-initiated merges, cross-campaign memory *writes* by the director (reads only this change), UI.
