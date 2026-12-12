# Proposal: evidence-export (receipt provenance, stable JSONL ledger export, per-task evidence pack)

## Why

The cost/trust ledger is what separates af from the crowded orchestrator
field: every attempt leaves a receipt carrying measured-not-declared cost,
an agent-vs-infra failure class, contract verdicts and the gate-failure tail
that seeds the retry. UCB1 routes on it; `af cost` reports it. But today the
ledger is an *internal* format with no product surface:

1. **Not attributable to an artifact.** A receipt names task, worker and
   model — never the commit it produced or the base it was cut from. "Who
   merged what, through which gate, at which cost" cannot be answered from
   the ledger alone.
2. **No proof of the gate.** Only the failure tail survives. A merged
   receipt cannot show *which* gate output approved it.
3. **Not consumable.** Receipts are per-file pretty JSON under
   `<state>/receipts/`, unversioned, with no stability promise. Nothing can
   ingest them: no audit trail, no GRC evidence, no OTel pipeline.
4. **Not packaged.** The declaration (tasks.json), the receipts, the
   decision journals and the git facts live in four places.

Orchestration is being bundled (GitLab Duo Agent Platform, GitHub Agentic
Workflows). Evidence is not. This change turns the ledger into the product:
versioned, attributable, exportable, packable — without changing a single
ledger number.

## What changes

Three deltas against existing capabilities (no new capability dirs):

- **state** — receipt provenance: every new receipt carries
  `receipt_version`, `af_version`, `base_commit`, `commit` and a `gate`
  proof (`exit_code`, `sha256`, `bytes`). All optional with serde defaults;
  receipts written before this change stay loadable and total identically.
  `worktree::merge` returns the merge commit it created.
- **cli** — `af cost --export PATH` writes the selected receipts as
  schema-v1 JSON Lines (frozen key set, additive-only evolution,
  deterministic). `af evidence --task ID [--out PATH]` emits one JSON
  evidence pack: the task's declaration, its receipts (schema v1), the
  journal records that mention it, and the git facts of its merge.
- **docs** (no spec delta) — README, arc42 and CHANGELOG.

## Impact

- Specs: `state` (ADDED: Receipt provenance), `cli` (ADDED: Cost ledger
  export, Evidence pack).
- Code: `src/state.rs`, `src/worktree.rs`, `src/execute.rs`,
  `src/run/{mod,recover,reuse}.rs`, `src/version.rs`, `src/main.rs`,
  `src/run/cost.rs`; new `src/export.rs`, `src/evidence.rs`.
- Dependencies: `sha2` (pure Rust) for the gate-proof digest.
- Compatibility: additive only. The `af cost` text report is byte-identical.
  Ledger arithmetic (cost, trust, waste) is untouched.
- Non-goals: OTLP wire export (JSON Lines is collector-ready — filelog /
  OTel file receiver), signatures or keyless attestations (a digest is not
  a signature), normalizing legacy receipts, aggregate routing benchmarks
  across campaigns (the routing dataset is a separate change).
