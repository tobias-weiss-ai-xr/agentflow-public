# Proposal: receipt-nanos-order

## Why

Receipts written within the same second sort by their file name, and the
sub-second nanos in that name were not zero-padded: `…-50000000x.json`
vs `…-123456789x.json` compare as text, so 123 456 789 sorted before
50 000 000 and the ledger shuffled. Everything that reads `last()` saw the
wrong receipt — `af cost`'s latest entry, `af status --json` verdicts and
the director journal's spend accounting. The director CI run
(`apply_response_ledgers_parses_applies_and_journals`) failed on exactly
this; locally it passed, because the mis-order needs two nanos values
whose text and numeric order disagree (~5% of pairs).

## What Changes

- New receipt names zero-pad the nanos (9 digits), so the on-disk names
  sort chronologically as plain text.
- `load_receipts` normalizes the nanos segment of every name (old
  unpadded ones included) before comparing, so existing state dirs get
  the right order too.
- The storage conformance suite gains the equal-timestamp check:
  same-second receipts load in append order.

## Impact

- `src/state.rs` (`append_receipt`, `load_receipts_checked`), the state
  spec's "Storage backend conformance suite" requirement. No on-disk
  format change beyond the name padding; old receipts stay loadable.
