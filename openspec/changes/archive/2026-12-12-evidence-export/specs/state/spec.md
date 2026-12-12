# evidence-export — state delta

## ADDED Requirements

### Requirement: Receipt provenance

Every receipt af writes SHALL carry provenance that attributes the attempt
to the orchestrator that ran it, the exact gate run, and the exact git
artifact:

- `receipt_version` — the receipt schema version, `1` for every receipt
  written from this change on. The field SHALL have a serde default of `0`,
  so a receipt written before this change (which lacks the key) loads as
  version `0`.
- `af_version` — the running af's own version string, exactly as
  `af --version` prints it.
- `base_commit` — the merge-target commit the attempt branch was cut from:
  the merge base of the attempt branch and the merge target, taken before
  the attempt is merged. `None` when no attempt branch exists when the
  receipt is written.
- `commit` — the commit on the merge target that brought the attempt's work
  in: the commit `worktree::merge` creates. Set on `merged` receipts and on
  `recovered` bookkeeping receipts; `None` on `failed`, `verified` and
  `interrupted` receipts.
- `gate` — `None` when no gate ran for the attempt; otherwise an object
  with `exit_code` (the gate process's status, `null` when it was killed by
  the timeout), `sha256` (lowercase hex SHA-256 of the gate's combined
  stdout and stderr — the byte stream whose tail a failed receipt's `error`
  carries) and `bytes` (the length of that stream).

Every provenance field SHALL be optional with a serde default, so receipts
written by older af versions remain loadable. Provenance SHALL NOT alter
ledger arithmetic: cost, trust and waste statistics SHALL be computed
exactly as before.

#### Scenario: merged receipt names both commits

WHEN an attempt passes its acceptance gate and is merged
THEN its receipt carries `receipt_version` 1, the running af's `af_version`, a `base_commit` equal to the merge base taken before the merge, a `commit` equal to the merge commit on the merge target, and a `gate` with `exit_code` 0 and the digest of the gate's output.

#### Scenario: gate failure carries the gate proof

WHEN an attempt fails only at the acceptance gate
THEN the failed receipt carries `receipt_version` 1, `af_version` and `base_commit`, a `gate` whose `exit_code` is the gate's non-zero status and whose digest covers the same output whose tail is in `error`, and `commit` `None`.

#### Scenario: attempt without a gate has no gate proof

WHEN a receipt is written for an attempt or bookkeeping outcome for which no gate ran
THEN `gate` is `None`, and `commit` is `None` unless the receipt records a merge.

#### Scenario: legacy receipts stay loadable

WHEN receipts written before this change are read
THEN they load unchanged, read as `receipt_version` 0, and the `af cost` text report over them is byte-identical.
