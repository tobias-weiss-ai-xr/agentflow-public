## MODIFIED Requirements

### Requirement: Storage backend conformance suite

`af` SHALL define a `StateStore` persistence interface — `status_file`, `load`,
`save`, `append_receipt`, `load_receipts` — and SHALL provide a reusable
conformance suite that any backend must pass. The suite SHALL assert that a
torn write never corrupts the readable status file, that receipts are
append-only (equal keys never overwrite one another), that `load_receipts`
returns receipts ordered by timestamp — and, within one timestamp, in the
order they were appended — and that a saved status map round-trips
through a fresh handle. The shipped JSON `Store` SHALL pass the suite.

#### Scenario: torn write never corrupts

WHEN a status write is interrupted and a partial temp file is left behind
THEN loading the store returns the last complete map and never the partial file.

#### Scenario: receipts are append-only

WHEN two receipts with the same task, attempt and timestamp are appended
THEN both are present when receipts are loaded, with no overwrite.

#### Scenario: receipts order by timestamp

WHEN receipts are appended out of timestamp order
THEN `load_receipts` returns them sorted ascending by timestamp.

#### Scenario: same-timestamp receipts keep append order

WHEN several receipts with the same timestamp are appended one after another
THEN `load_receipts` returns them in append order — the sub-second part of a receipt's identity is compared as a number, never as text.

#### Scenario: save round-trips across reopen

WHEN a status map is saved and a fresh handle over the same location is opened
THEN it loads an equal map.

#### Scenario: shipped backend conforms

WHEN the conformance suite is pointed at `Store`
THEN every check passes.
