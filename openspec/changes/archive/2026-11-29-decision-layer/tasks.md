# Tasks: decision-layer

## 1. Config: decisions block (`src/config.rs`)

- [x] 1.1 Add `Decisions { worker, apply_at, escalate_at, timeout_s }` with defaults 0.9 / 0.45 / 10, `TasksFile.decisions` / `Config.decisions`, and `Config::decider_worker()` (the name to exclude from routing).
- [x] 1.2 `validate_decisions`: enabled worker, `command` present, `0 < escalate_at < apply_at < 1`, `timeout_s >= 1`; errors name the field. `// spec: config/decision-layer-block`
- [x] 1.3 Tests (`tests/contract_config.rs`): absent block no-op; unknown worker; worker without command; inverted edges; zero timeout. `// spec: config/decision-layer-block#absent-decisions-block-is-a-no-op` … `#a-zero-timeout-is-rejected`
- [x] 1.4 Routing exclusion in `pick_worker` (decide worker never selected). `// spec: decisions/decide-worker-is-never-routed-task-work`

## 2. Decision transport and journal (`src/decision/{mod,journal}.rs`)

- [x] 2.1 `execute::consult_cli` takes a prompt label (`director`/`decide`) so decide prompts land in `prompts/decide-<n>.md`.
- [x] 2.2 `Decider::new(cfg, st) -> Option<Decider>`; `Decider::ask(st, store, point, reason, task, attempt, question_id, question, options, log) -> Verdict` — request file, subprocess with the block's timeout and no stall timer, response parsing (`option_ids` + `probabilities`, `choice` fallback), banding, `__decide__` receipt.
- [x] 2.3 `journal::Record` + `Journal::{append, read_all, path}` on `<state>/decisions.jsonl`; the record is written once, after the caller fills `action/applied/note`. `// spec: decisions/decision-activity-is-journaled`
- [x] 2.4 Unit tests: banding at the edges; parsing (full, `choice`-only, missing probabilities, garbage); timeout/non-zero exit ⇒ error + defer. `// spec: decisions/triage-asks-two-bounded-questions#confidence-bands-follow-the-configured-edges`, `#response-without-a-distribution-is-an-error`, `decisions/decision-layer-fails-open#a-failing-decide-worker-changes-nothing`

## 3. Triage checkpoint (`src/decision/triage.rs`, `src/run/loop.rs`)

- [x] 3.1 Question builders: `fault` (5 options) and `next` (4 options) with the bounded state (task id/title/description/accept truncated, gate tail, worker/model, attempt history). `// spec: decisions/triage-asks-two-bounded-questions`
- [x] 3.2 `reap`: triage after the three rules, before re-arming; apply-band actions (`retry`, `escalate_cascade` → `cascade_top`, `give_up`, `needs_revision` queued); escalate band → queue with leaning; defer → today's path. `reap` returns `Reaped { exhausted, revise }`. `// spec: decisions/failed-attempts-are-triaged-only-where-the-rules-cannot-decide`, `decisions/triage-actions-ride-existing-rails`
- [x] 3.3 Loop: `triage` decision point (f) drained after reap (reason `triage`, one consult per reap); `infra_config` apply-band warning. `// spec: director/director-is-consulted-only-at-decision-points#triage-revision-request-consults-the-director`, `decisions/campaign-wide-config-faults-are-surfaced`
- [x] 3.4 `TaskStatus.cascade_top` + dispatch on `cascade.last()` when set and the attempt will run an agent; flag cleared then. `// spec: scheduling/cascade-escalation-routing#a-decision-layer-escalation-jumps-to-the-strongest-cascade-worker`
- [x] 3.5 E2E (`tests/e2e_decisions.rs`, scripted shell decide worker): no block ⇒ no invoke/no journal; decide worker never routed; deterministic fault never reaches the decide worker; give_up after one attempt; needs_revision consults director / falls back without director; escalate_cascade without cascade falls back; mid-band consults/defers; infra_config warning; journal + `__decide__` receipts; failing decide worker changes nothing; absent block unchanged.

## 4. Director pre-screen (`src/director/control.rs`)

- [x] 4.1 `at_focusing` takes `decider: Option<&mut Decider>`; after the skip checks, ask the pre-screen question; apply-band proceed/declare_done/give_up ⇒ `Consulted::skipped("decision: …")` without a round; else consult. `// spec: decisions/director-consults-are-pre-screened`
- [x] 4.2 E2E: high-confidence proceed skips the consult (no director record, no round); intervene consults; leaning pre-screen consults; `--no-director` leaves the pre-screen untouched. `// spec: decisions/director-consults-are-pre-screened#high-confidence-proceed-skips-the-consultation`, `#intervene-consults-the-director`, `#a-leaning-pre-screen-consults-the-director`, `director/director-is-consulted-only-at-decision-points#pre-screened-out-consultation-consumes-no-round`

## 5. Report + CLI (`src/decision/report.rs`, `src/main.rs`)

- [x] 5.1 `report(state_dir)`: per (point, question) counts, bands, top answers, mean p, errors; realized next-attempt pass share for applied retry/escalate_cascade; uncalibrated warning; empty journal message. `// spec: cli/decision-report`
- [x] 5.2 `af decisions` subcommand (usage text, config-loading command list). Tests in `tests/cli.rs` / unit tests on a synthetic journal. `// spec: cli/decision-report#report-with-no-decisions`, `#report-summarizes-bands-and-outcomes`, `#uncalibrated-decide-worker-is-flagged`

## 6. Shim, docs, traceability

- [x] 6.1 `scripts/decide-shim.py` (stdlib urllib: read request file, POST `<url>/decide`, print response, non-zero exit on error) + usage note in README.
- [x] 6.2 Docs: ADR-18 in `docs/arc42/09-architecture-decisions.md`; `05-building-block-view.md` + `06-runtime-view.md` for the new module and the two checkpoints; README (`decisions` block, decide worker, `af decisions`); CHANGELOG.
- [x] 6.3 `cargo test --test spec_traceability` green with markers for every scenario; gates: fmt, clippy `-D warnings`, full `cargo test`, coverage ≥ `.coverage-min`, `openspec validate --strict`.
- [x] 6.4 Public sync (generic content; host names as placeholders), leak scan zero, public CI green.
