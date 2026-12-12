# evidence-export — cli delta

## ADDED Requirements

### Requirement: Cost ledger export

`af cost --export PATH` SHALL write the receipts selected by the existing
`--task`, `--last` and `--since` filters as JSON Lines — exactly one
complete JSON object per line, no pretty-printing, in ledger order — and
SHALL NOT print the text report. `PATH` `-` SHALL write the records to
standard output; any other `PATH` SHALL be replaced atomically (a temp file
in the same directory, then rename). The command SHALL exit 0 and print the
one-line summary `exported <N> receipts to <PATH>` — on standard error when
`PATH` is `-`, on standard output otherwise. Unreadable (torn) receipts
SHALL be reported exactly as the text report reports them (`warning:` lines)
and SHALL NOT block the export of the readable history.

Each line SHALL be an export record of schema version 1 with this key set,
in this order:

`schema_version`, `task`, `attempt`, `ts`, `outcome`, `worker`, `model`,
`failure_class`, `wall_clock_s`, `turns`, `tokens`, `prompt_tokens`,
`completion_tokens`, `cost_micros`, `cost_est_micros`, `cost_basis`,
`contracts`, `error`, `receipt_version`, `af_version`, `base_commit`,
`commit`, `gate`.

- `schema_version` is the integer `1`.
- Receipt fields are copied under their receipt names; an absent or `None`
  value is JSON `null`; a receipt lacking `receipt_version` exports `0`.
  `contracts` is the receipt's array or `null`; `gate` is the receipt's
  object or `null`.
- `cost_basis` is `"measured"` when the receipt carries `cost_micros`;
  otherwise `"estimated"` when the ledger's own estimate for the attempt
  (the worker's declared basis applied by `cost::attempt_expense`) yields a
  MICRO-USD figure; otherwise `null`. `cost_est_micros` is that figure:
  equal to `cost_micros` when measured, the estimate when estimated,
  `null` otherwise. A worker absent from the loaded workers config
  contributes no estimate — never a guess.

The schema SHALL be stable: v1 keys are never renamed or removed, new keys
may only be appended, consumers MUST ignore unknown keys, and an
incompatible change SHALL bump `schema_version`. The export SHALL be
deterministic: the same receipts and config produce byte-identical output
(no timestamps, no environment data).

#### Scenario: export writes one JSON object per line

WHEN the ledger holds receipts for several tasks and `af cost --export out.jsonl` runs
THEN `out.jsonl` has exactly one line per receipt, each line parses as one JSON object with the v1 key set in order and `schema_version` 1, and the summary line reports the count.

#### Scenario: export honors the cost filters

WHEN `af cost --export out.jsonl --task ID` runs
THEN `out.jsonl` holds exactly the receipts the text report would select for the same filter — the same ledger selection, in the same order.

#### Scenario: dash writes the records to standard output

WHEN `af cost --export -` runs
THEN the records go to standard output with nothing else on it, and the summary line goes to standard error.

#### Scenario: export is deterministic

WHEN the same ledger is exported twice
THEN the two outputs are byte-identical.

#### Scenario: torn receipts warn but do not block

WHEN a receipt file is unreadable
THEN the export prints the same `warning:` line as the text report, writes every readable receipt, and exits 0.

### Requirement: Evidence pack

`af evidence --task ID [--out PATH]` SHALL emit exactly one JSON document —
the evidence pack of that task — to standard output, or, with `--out`, to
`PATH`, replaced atomically. An unknown task id SHALL produce a non-zero
exit status, a one-line error on standard error naming the id, and nothing
on standard output.

The pack SHALL have schema version 1 with this key set, in this order:

`schema_version`, `task`, `receipts`, `journal`, `git`.

- `schema_version` is the integer `1`.
- `task` copies the task's declaration from the loaded tasks config: `id`,
  `title`, `deps`, `scope`, `accept`, `repo` (values verbatim).
- `receipts` holds every export-schema-v1 record of the task's receipts, in
  ledger order.
- `journal.decisions` holds every record of `decisions.jsonl` whose `task`
  equals the id, verbatim, in file order; `journal.director` holds every
  record of `director.jsonl` whose `tasks` map contains the id, verbatim, in
  file order. A missing journal file yields an empty array.
- `git` is `null` when the task has no receipt carrying a `commit`, or when
  the diff cannot be computed; otherwise an object with `base_commit`,
  `commit` (from the newest merged or recovered receipt) and `diffstat` —
  the standard output of `git diff --stat <base_commit>..<commit>` run in
  the task's repo. `base_commit` is `null` when the receipt carries none,
  in which case `diffstat` is `null` as well.

A missing or unreadable source SHALL degrade to an empty part of the pack,
never to an error: the pack is evidence of what exists.

#### Scenario: pack joins declaration, receipts, journal and git

WHEN a merged task has receipts, a decision journal record naming it, a director journal record listing it, and a merge commit
THEN the pack carries its declaration, its receipts as v1 records, exactly those two journal records under `journal`, and a `git` object whose `diffstat` is the diff of `base_commit..commit`.

#### Scenario: pack of an unmerged task has no git facts

WHEN the task's receipts carry no `commit`
THEN `git` is `null` and the receipts and journal parts are still present.

#### Scenario: unknown task exits non-zero

WHEN `af evidence --task nope` runs for an id that is not in the tasks config
THEN the command exits non-zero, prints one line naming the id on standard error, and prints nothing on standard output.

#### Scenario: out writes atomically

WHEN `af evidence --task ID --out pack.json` runs
THEN `pack.json` parses as one JSON document and no temporary file is left behind in its directory.
