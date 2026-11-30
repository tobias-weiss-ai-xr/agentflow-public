# Proposal: decision-layer (a calibrated decision model between the rules and the director)

## Why

`af run` decides with two very different instruments today. Most failures
are classified by a regex (`classify_failure`) and handled by fixed counters
— the right tool for transport faults, but blind to *why* an agent run
failed its gate. Everything the rules cannot decide is escalated to the
generative director (ADR-17), which is consulted at five points, writes prose
and costs a full LLM round. Between the two there is nothing: no cheap,
frequent, narrow-answer judgement of "is this failure worth another full
attempt, a stronger model, a task revision, or nothing at all?"

The fleet forensics make the gap expensive: in one campaign 160 of 167
"agent" failures were a configuration fault (`openspec/changes/archive/
2026-11-25-usable-model-list/proposal.md`). Every task burned its full
attempt budget on a fault no retry could fix. A decision model answering
"whose fault, what next" with a probability would have flagged the fault on
attempt one and saved the remaining attempts.

The state of the art calls for exactly this shape — a structured layer
between rule engines and generative LLMs used for agent checkpoints and
hybrid routing at confidence bands, where the fit is frequent, narrow-answer,
data-heavy and governed decisions. Agentflow's failure handling is all four.

## What Changes

- **`decisions` block (new, optional, top-level `tasks.json`).** Names a
  **decide worker** — an ordinary `workers.json` entry whose `command` is a
  shim answering one bounded question per invocation with a probability
  distribution — and two band edges (`apply_at` 0.9, `escalate_at` 0.45).
  Absent ⇒ byte-for-byte today's behaviour (hard contract).
- **Triage checkpoint (A).** Every failed attempt the rules leave
  undetermined — a failed gate, or a non-infra failure with retries left —
  is triaged by two questions (`fault`, `next`), each one forward pass with
  at most five options. Band on `next`: **apply** (> `apply_at`) acts
  directly (`retry`, `escalate_cascade`, `give_up`, `needs_revision`);
  **escalate** (`escalate_at`..`apply_at`) consults the director with the
  model's leaning; **defer** (< `escalate_at`) keeps today's policy.
- **Director pre-screen (B).** One question in front of each director
  consultation: a high-confidence `proceed`/`declare_done`/`give_up` skips
  the consult (no round consumed); anything else consults as today. The
  pre-screen can only *remove* consults, never add them.
- **Fails open everywhere.** Decide worker missing, slow, crashing or
  unparseable ⇒ journaled error, defer band, pre-existing policy. A broken
  decision layer never fails a task or changes an exit code.
- **Campaign-wide config-fault warning.** `fault` = `infra_config` at the
  apply band prints one warning per task — the campaign is not stopped.
- **Decision journal + report.** `<state dir>/decisions.jsonl` (ADR-3) and a
  `__decide__` receipt per invocation; `af decisions` summarizes bands, top
  answers, mean confidence, errors and — where a ground truth exists — the
  realized next-attempt pass rate, and flags an uncalibrated worker.
- **Shim + serving side (outside af's code paths).** `scripts/decide-shim.py`
  (stdlib) forwards the question file to a `decide-server` (llama.cpp
  option log-probabilities with a fitted temperature) or any later backend
  (a hosted instruction model through a command shim, a native decision
  model). The
  first validation backend is local open weights on the Windows box.

## Capabilities

### New capabilities

- `decisions`: opt-in block, routing exclusion, triage trigger rules,
  questions and bands, actions on existing rails, director pre-screen,
  fail-open, config-fault warning, journal, offline testability.

### Modified capabilities

- `config`: `decisions` block + validation.
- `director`: decision points gain (f) triage revision request; pre-screen
  in front of (a)–(e), removed consults consume no round.
- `scheduling`: a triage `escalate_cascade` dispatches the next agent
  attempt on the last cascade entry regardless of attempt number.
- `cli`: `af decisions` report.

## Impact

- Code: `src/decision/` (new: `mod.rs`, `journal.rs`, `triage.rs`,
  `report.rs`), `src/config.rs` (block + validation + routing exclusion),
  `src/run/loop.rs` (triage in `reap`, `triage` decision point, cascade
  flag at dispatch), `src/director/control.rs` (pre-screen in
  `at_focusing`), `src/state.rs` (`cascade_top`), `src/execute.rs`
  (`consult_cli` prompt label), `src/main.rs` (`af decisions`),
  `scripts/decide-shim.py`.
- Specs: deltas for `decisions`, `config`, `director`, `scheduling`, `cli`.
- Docs: ADR-18 (`docs/arc42/09-architecture-decisions.md`), building-block
  and runtime chapters, README (block, command, shim), CHANGELOG.
- ADR-1 holds: af still never talks to a model provider — the decide worker
  is a subprocess with a `command`, exactly like the director's worker.
- Ops prerequisite (not code): a `decide-server` reachable from the af host
  (on the Windows box next to llama.cpp, bound on the LAN/VPN interface).

## Non-goals

- No new exit codes, no campaign halt on a model's answer, no automatic
  task rewriting by the decision model (the director's monopoly).
- No calibration fitting inside af (`af decisions` reports; the fit lives in
  the serving side).
- No `rerun_gate` action: a failed gate already re-runs gate-only on the
  next attempt without re-paying the agent (scheduling/retry-reuses-verified-
  agent-work).
- Director pre-screen does not choose the director's action type; the
  generative director does, only when invited.
