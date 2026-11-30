# Design: decision-layer

## Context

Two decision instruments exist: a regex classifier with fixed counters
(`execute::classify_failure`, `repeated_gate_defect`, the attempt ceiling,
UCB1 routing) and the generative director (ADR-17, five points, typed
actions). The gap between them — cheap, frequent, narrow judgements — is
where a decision model fits. Constraints: ADR-1 (af never talks to a model
provider; workers are subprocesses), ADR-3 (journals are greppable JSONL),
ADR-6 (gates decide), ADR-17 (the director is the only writer of tasks),
offline tests only, and the user's band policy **act / escalate / defer**.

The serving side is a `decide-server` (a companion service, not part of this repo): `POST /decide
{question, options[1..5]}` → `{choice, option_ids, probabilities,
raw_probabilities, temperature, calibrated}`; one forward pass per request;
options are rendered as letters A..E, so **every question has at most five
options**. Its first backend is llama.cpp on the Windows box (Gemma-4
option log-probabilities, temperature fitted on CommonsenseQA — a transfer,
hence the realized-outcome reporting below).

## Goals / Non-goals

- Goals: opt-in; two checkpoints (triage, pre-screen); act/escalate/defer
  bands; every effect on existing rails; fail open; journal + report; fully
  offline-testable; model swap = `command` change.
- Non-goals: new exit codes; stopping a campaign on a model's answer;
  calibration fitting in af; choosing director action types.

## Decisions

### D1 — The decide worker is an ordinary `command` worker (ADR-1 intact)

`workers.json` entry with `command`: af writes the request to
`<state>/prompts/decide-<n>.md` and runs `command` with `{prompt}` replaced
by that path (`execute::consult_cli`, the director's transport; the prompt
label becomes a parameter). The shim forwards the file to the server and
prints the response. Validation requires `command` (a `cli`-style worker
would run a chat turn, not a classifier). The worker is excluded from task
routing by name, like the director's (`pick_worker`).

Request file (= decide-server contract): `{"question": "<state>…<ask>",
"options": [{"id": "retry", "text": "…"}…]}`. Response: the server's JSON;
af reads `option_ids` + `probabilities` (same length), falls back to
`choice` index + a single probability when only those exist, and treats
anything else as an error (defer).

### D2 — Triage runs in `reap`, after the rules, only when undetermined

Order inside the `Failed` branch of `reap`: (1) `repeated_gate_defect` ⇒
`Failed` (rule); (2) attempt ceiling ⇒ `Failed` + `exhausted` (rule,
director point (b)); (3) infra-class error ⇒ `Ready` (rule, backoff); (4)
otherwise, if a `Decider` exists ⇒ triage. Class (3) reuses
`classify_failure(e) == "infra"` — the same predicate the router trusts.

Triage asks `fault` then `next`. Band from `next`'s top probability:

| band | effect |
|---|---|
| apply | `retry` → `Ready` as today; `escalate_cascade` → `cascade_top = true` + `Ready` (no cascade ⇒ not applied, `Ready`); `give_up` → `Failed`, last_error `decision: give_up (p=0.97, fault=task_spec)`, pushed to `exhausted`; `needs_revision` → task id queued for a director consult with reason `triage` (no director ⇒ not applied, `Ready`) |
| escalate | director declared ⇒ `triage` consult carrying the leaning; else `Ready` |
| defer / error | `Ready` as today |

The `triage` director point (f) is drained right after reap in the loop,
before point (b), one consultation per reap naming every queued task. It
counts as a round like any consultation. `Decider` is owned by `run_loop`
(`Option<Decider>`), built from `cfg.decisions`; the pre-screen receives it
as a parameter of `Control::at_focusing`.

### D3 — `escalate_cascade` = jump to the last cascade entry

Attempt N dispatches on `cascade[N-1]`; "bump by one" past a two-tier
cascade would fall back to UCB1 — possibly the cheapest worker. So the flag
means "next agent attempt on `cascade.last()`". Persisted as
`TaskStatus.cascade_top` (serde default false). At dispatch: if the flag is
set and the task has a cascade, `cascade.last()` wins when enabled and free
(else the usual fallback); the flag is cleared only when the dispatched
attempt will run an agent — i.e. the persisted phase is not `AgentDone`
(a gate-only retry follows a fresh gate failure and must not consume it).

### D4 — Pre-screen inside `Control::at_focusing`, after the budget check

Skip conditions (`--no-director`, budget exhausted) come first: a consult
that would not happen is not pre-screened. Then one question with the point,
its explanation, and a compact board (counts by state, rounds/tasks/spent
vs caps). Apply band: `proceed`/`declare_done`/`give_up` ⇒
`Consulted::skipped("decision: <answer> (p=…)")` — no round, no director
record; `intervene` ⇒ consult. Other bands and errors ⇒ consult. The loop
already treats "director created nothing" as the terminal path, so a
pre-screened `give_up` at deadlock/goal-unmet exits 2/4 exactly as a director
`give_up` does; elsewhere it equals `proceed`.

### D5 — Fail open, one error surface

`Decider::ask` returns `Verdict { band, error, … }`; every error (spawn
failure, non-zero exit, timeout, unparseable JSON, missing distribution) is
a journaled `error` with `band = defer`. Triage and pre-screen branch on the
band only, so no path can propagate an error into task state.

### D6 — Journal and receipts

`decisions.jsonl` record: `ts, seq, point ("triage"|"prescreen"), reason,
task, attempt, question, options[], probabilities{}, raw_probabilities[],
top, p, band, action, applied, note, calibrated, temperature, wall_clock_s,
error`. `action`/`applied`/`note` are filled by the caller after the effect
is known (journal append happens then, so the record is written once).
Receipt per invocation: task `__decide__`, outcome `decided`/`error`,
`cost_micros: Some(0)`, measured wall-clock.

### D7 — `af decisions` report

Group by `(point, question)`: n, bands, top answers, mean p, errors. For
triage `next` with applied `retry`/`escalate_cascade`: realized pass share =
next receipt of the task after the record's `seq`-ordered timestamp has
outcome `merged`/`verified`. Warn when any record has `calibrated: false`.

## Risks / Trade-offs

- **Transfer calibration** (CommonsenseQA temperature): bands may be miscal-
 ibrated for campaign data → mitigated by the report's realized outcomes and
  conservative defaults (defer below 0.45, act only above 0.9).
- **Latency in `reap`**: two forward passes (~0.1–0.5 s each locally) run on
  the loop thread; the director consult already does the same. Timeout 10 s.
- **Wrong `give_up`**: a task fails early on a wrong high-confidence answer;
  nothing merges on it, the director's `retries_exhausted` point still sees
  the task, and `af recover --task` re-arms by hand.

## Migration Plan

Purely additive. No `decisions` block ⇒ no code path changes (pinned by the
unchanged legacy + director suites). Docs: ADR-18, arc42 05/06, README.
Public repo: generic content only (host names appear as placeholders).

## Open Questions

- Second backend (a hosted instruction model through a command shim) —
  later change; the `command` contract already allows it.
- Whether `fault` should ever act on its own (today: warning only).
