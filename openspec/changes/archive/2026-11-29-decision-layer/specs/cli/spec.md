# decision-layer — cli delta

## ADDED Requirements

### Requirement: Decision report

`af decisions` SHALL print the decision journal (`<state dir>/decisions.jsonl`)
as a report per checkpoint and question: the number of answers, the band
histogram (apply / escalate / defer), the distribution of top answers, the
mean top probability, the error count, and — where a ground truth exists —
the realized outcome: for triage actions `retry` and `escalate_cascade`, the
share of next attempts that passed their gate; for `give_up`, nothing (no
later attempt exists by construction). The report SHALL mark an uncalibrated
decide worker (`calibrated` false on any record) with a visible warning. With
no journal the command SHALL say so and exit `0`.

#### Scenario: report with no decisions

WHEN `af decisions` runs in a state dir without `decisions.jsonl`
THEN it prints that no decisions were recorded and exits `0`.

#### Scenario: report summarizes bands and outcomes

WHEN the journal holds triage records in every band, one of which re-armed a task whose next attempt merged
THEN `af decisions` prints per-question counts, the band histogram, the mean top probability, and the realized next-attempt pass share for the re-armed tasks.

#### Scenario: uncalibrated decide worker is flagged

WHEN any record carries `calibrated` false
THEN `af decisions` prints a visible warning saying the probabilities are not calibrated.
