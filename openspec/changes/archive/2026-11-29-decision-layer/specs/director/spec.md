# decision-layer — director delta

## MODIFIED Requirements

### Requirement: Director is consulted only at decision points

When a campaign declares a director, `af run` SHALL consult it only when one of these decision points is reached: (a) the scheduler detects a deadlock, (b) a task exhausts its retry attempts, (c) all in-scope tasks are done but the done gate fails, (d) the campaign's spent cost crosses the next multiple of a budget fraction, or (e) every `check_every_rounds` dispatch rounds (default 0 = never), or (f) the decision layer's triage of a failed attempt asks for a task revision (`needs_revision`; spec `decisions/triage-actions-ride-existing-rails`). Between decision points the director SHALL NOT be invoked, so a director's cost is bounded by the number of decision points and never by the number of attempts. When a `decisions` block is declared, every consultation at (a)-(e) SHALL first be pre-screened by the decision model (spec `decisions/director-consults-are-pre-screened`); a consultation the pre-screen removes SHALL NOT consume a director round.

#### Scenario: no consultation while work is progressing

- Given a campaign with a director and `check_every_rounds` unset
- When tasks are running and ready and no task has failed
- Then the director is never invoked during those rounds and `director.jsonl` stays empty

#### Scenario: exhausted task triggers a consultation

- Given a campaign with a director
- When a task exhausts its retry attempts
- Then exactly one director consultation occurs, whose request names that task and its receipt history

#### Scenario: triage revision request consults the director

- Given a campaign with a director and a `decisions` block
- When a failed attempt is triaged `needs_revision` at the apply band
- Then the director is consulted once with a `triage` request naming that task and the failure, and the consultation counts as a round

#### Scenario: pre-screened-out consultation consumes no round

- Given a campaign with a director and a `decisions` block
- When the pre-screen answers `proceed` above the apply band at a decision point
- Then the director is not invoked for that point, `director.jsonl` records nothing, and the director's rounds-used count is unchanged
