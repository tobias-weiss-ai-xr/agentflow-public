## 1. Implementation

- [x] 1.1 RED: `state::tests::same_second_receipts_order_by_numeric_nanos` — crafted same-second names whose text order disagrees with their numeric order
- [x] 1.2 GREEN: zero-pad the nanos in `append_receipt`; `receipt_order` normalizes the nanos segment (padded or not) before the sort in `load_receipts_checked`
- [x] 1.3 Conformance suite: `check_same_timestamp_receipts_keep_append_order` + test with the new scenario marker

## 2. Gates

- [x] 2.1 `cargo test --lib state::`, `--lib director::`, `--test e2e_director`, `--test conformance`, `--test receipt_atomic`, `--test ledger_truth`
- [x] 2.2 `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`
- [x] 2.3 `openspec validate --all --strict`
