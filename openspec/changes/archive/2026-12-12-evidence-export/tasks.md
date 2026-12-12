# Tasks: evidence-export

## 1. Receipt provenance (state)

- [x] 1.1 Add `receipt_version`, `af_version`, `base_commit`, `commit` and `gate: Option<GateProof>` to `Receipt` (`src/state.rs`), all with serde defaults; update every `Receipt { … }` literal in `src/` and `tests/`.
- [x] 1.2 Make `worktree::merge` return the merge commit it creates; adapt the four call sites (`src/execute.rs`, `src/run/recover.rs` ×2, `src/run/reuse.rs`).
- [x] 1.3 Populate provenance where the information is at hand: merged and gate-failed receipts (`src/execute.rs`), verified/failed/infra receipts (`src/run/mod.rs`), recovered receipts (`src/run/recover.rs`, `src/run/reuse.rs`).
- [x] 1.4 Derive `GateProof` from the gate's `CmdOut` (`sha2`); expose the af version string from the library (`src/version.rs`).
- [x] 1.5 Tests: merged receipt names both commits; gate failure carries the proof; no gate → `None`; legacy receipts load and total identically.

## 2. Cost ledger export (cli)

- [x] 2.1 `src/export.rs`: schema-v1 record projection and the JSON Lines writer (pure functions, deterministic).
- [x] 2.2 `af cost --export PATH` (`-` = stdout, atomic file write, summary line, torn-receipt warnings); CLI tests in `tests/export_cli.rs`.

## 3. Evidence pack (cli)

- [x] 3.1 `src/evidence.rs`: pack assembly — declaration, receipts, journal records, git diffstat.
- [x] 3.2 `af evidence --task ID [--out PATH]`; CLI tests in `tests/evidence_cli.rs`.

## 4. Docs

- [x] 4.1 README: `--export` in the `af cost` reference, `af evidence` in the command list, an "Evidence" paragraph in Features.
- [x] 4.2 arc42 building-block view: the `export` and `evidence` modules; CHANGELOG `[Unreleased]` → `Added`.

## 5. Archive

- [x] 5.1 Archive this change (syncs the deltas into `openspec/specs/`) and add `// spec:` traceability markers for the three new requirements; `cargo test --test spec_traceability` green.
