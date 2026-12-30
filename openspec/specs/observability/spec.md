# observability Specification

## Purpose
Makes monitoring of af campaigns a **native, documented, tested capability**:
a frozen, versioned metric contract ("metric contract v1") emitted as a
Prometheus textfile (for the node_exporter textfile collector), a Grafana
dashboard generated from that contract, install examples, and offline tests
that pin the contract. Anyone running af can push the same `af_campaign_*`
metrics into a Prometheus + Grafana stack without reverse-engineering the
collector. Phase A ships the contract, collector, dashboard, generator, docs
and tests with **zero Rust changes**; Phase B (roadmap, designed-for here) is
a native `af metrics` subcommand emitting the identical contract.

## Requirements

### Requirement: Metric contract v1 defines exactly ten families

The observability capability SHALL expose campaign metrics through a frozen,
versioned contract, **metric contract v1**, emitted in Prometheus text
exposition format. Contract v1 SHALL consist of exactly the following ten
families with exactly these labels — no additional families, no additional
labels, no omissions:

| Family | Labels | Meaning |
|---|---|---|
| `af_campaign_active` | `repo`, `campaign` | `1` while the campaign's `af run` process is alive |
| `af_campaign_uptime_seconds` | `repo`, `campaign` | `af.pid` mtime → now |
| `af_campaign_tasks_total` | `repo`, `campaign`, `status∈{done,running,failed,ready}` | run-state board |
| `af_campaign_attempts_total` | `repo`, `campaign` | attempts across tasks |
| `af_campaign_merged_total` | `repo`, `campaign` | receipts with outcome merged |
| `af_campaign_gate_failed_total` | `repo`, `campaign` | receipts with outcome gate_failed |
| `af_campaign_failed_total` | `repo`, `campaign` | other terminal-but-failed receipts |
| `af_campaign_spend_usd_total` | `repo`, `campaign` | measured provider spend (USD) |
| `af_worker_active_attempts` | `repo`, `campaign`, `worker` | in-flight attempts per worker |
| `af_campaign_stale` | `repo`, `campaign` | `1` when af.pid is dead but run-state still shows running tasks |

Every family SHALL carry the `repo` and `campaign` labels; the `status` label
SHALL appear only on `af_campaign_tasks_total` and only with the four values
`done`, `running`, `failed`, `ready`; the `worker` label SHALL appear only on
`af_worker_active_attempts`. Every emitting component — the Python collector
(scripts/af-metrics.py/.sh) today, the native `af metrics` subcommand in
Phase B — SHALL emit this identical contract, so dashboards and docs survive
the Phase A → Phase B transition untouched.

#### Scenario: every series carries repo and campaign

WHEN the collector runs against any state dir
THEN every emitted series of every v1 family carries both a `repo` and a
`campaign` label.

#### Scenario: status appears only on the tasks family, in the pinned values

WHEN the collector runs against a state dir whose run-state board contains
done, running, failed and ready tasks
THEN `af_campaign_tasks_total` exposes exactly four series — `status="done"`,
`status="running"`, `status="failed"`, `status="ready"` — and no other family
carries a `status` label.

#### Scenario: worker appears only on af_worker_active_attempts

WHEN the collector runs against a state dir with in-flight attempts
THEN in-flight attempts are exposed only as `af_worker_active_attempts` series
labelled with `worker` — one series per worker with work in flight — and no
other family carries a `worker` label.

#### Scenario: Phase B emitter is contract-identical

WHEN the future native `af metrics` subcommand replaces the Python collector
for a setup
THEN the emitted families, labels and semantics are identical to contract v1,
and the Grafana dashboard and docs require no changes.

### Requirement: The collector emits no host label

The collector SHALL NOT emit a `host` label on any metric. Host identity SHALL
be attached by the Prometheus scrape configuration, which adds the `host`
label per scrape job — this is non-negotiable rule 1 of the contract. The
example scrape config (`monitoring/examples/prometheus-af.yml`) SHALL
demonstrate that rule, and the Grafana dashboard SHALL resolve its host
template variable from the scraped data
(`label_values(af_campaign_active, host)`), so the same dashboard works across
hosts without collector-side host awareness.

#### Scenario: collector output contains no host label

WHEN the collector emits its textfile for any number of campaigns
THEN no emitted line contains a `host` label.

#### Scenario: the scrape config adds host per job

WHEN Prometheus scrapes the textfile via the example scrape job
THEN each ingested series carries a `host` label added by the scrape
configuration, not by the collector.

#### Scenario: dashboard selects hosts via the active family

WHEN a user opens the Grafana dashboard
THEN the host template variable is filled from
`label_values(af_campaign_active, host)` over the scraped series.

### Requirement: Active means a live af run process; staleness is explicit

`af_campaign_active` SHALL equal `1` exactly while the campaign's `af run`
process is alive (live pid), and the campaign SHALL otherwise be absent from
`af_campaign_active` — a finished campaign disappears. A state dir whose
`af.pid` names a dead process while run-state still shows running tasks SHALL
report `af_campaign_stale 1` (and `af_campaign_active 0`) — this is
non-negotiable rule 2 of the contract. The design leans on the textfile path:
node_exporter keeps serving the last textfile after af exits, which is exactly
what makes staleness detection possible; consequently any Phase B native
emitter SHALL still persist a textfile (or run as an always-on sidecar), never
depend on af staying alive.

#### Scenario: live run reports active, not stale

WHEN the collector runs against a state dir whose `af.pid` names a live
`af run` process
THEN `af_campaign_active` is `1` and `af_campaign_stale` is `0` for that
campaign.

#### Scenario: finished campaign disappears from active

WHEN a campaign's `af run` process has exited cleanly and the collector runs
THEN the campaign has no `af_campaign_active` series — it disappears rather
than reporting `0` as a live value.

#### Scenario: dead pid with running tasks is stale

WHEN a state dir's `af.pid` names a dead process while its run-state board
still shows tasks with `status="running"`
THEN the collector emits `af_campaign_stale 1` and `af_campaign_active 0` for
that campaign.

#### Scenario: last textfile survives af exit

WHEN af exits and node_exporter is scraped before the next collector run
THEN node_exporter still serves the last emitted textfile — the persistence of
the textfile, not a live process, is what the staleness signal relies on.

### Requirement: Contract v1 has a public Phase A repo layout

The capability SHALL live in the public repo at these Phase A locations
(design §3), with internal deployment plumbing (Ansible roles, host
inventories, scrape targets) staying private:

- `scripts/af-metrics.py` and `scripts/af-metrics.sh` — the collectors
  (already public), gaining `--version` and a doc header stating the two
  non-negotiable rules;
- `scripts/gen-dashboard-agentflow.py` — generates the dashboard;
  datasource-agnostic with default `DS_UID=${DS_PROMETHEUS}`;
- `monitoring/grafana/agentflow-campaigns.json` — the generated dashboard,
  datasource-agnostic;
- `monitoring/examples/prometheus-af.yml` — minimal scrape job plus the
  host-label rule;
- `monitoring/examples/af-metrics.service`, `af-metrics.timer`,
  `af-metrics.cron` — systemd timer and cron install alternatives;
- `docs/campaign-monitoring-prometheus.md` — how-to, metric reference
  (the v1 table), versioning policy, troubleshooting;
- `README.md` — a "Campaign monitoring" section pointing at that doc;
- `tests/test_af_metrics.py` — offline pytest: fixture state dirs → asserts
  the exact textfile lines of contract v1;
- `tests/test_dashboard_contract.py` — every dashboard query references only
  v1 families;
- `Makefile` — an `af-metrics-test` target wired into `check`.

#### Scenario: offline tests pin the contract

WHEN `tests/test_af_metrics.py` runs (offline, no network, no daemons) against
its fixture state dirs — live pid, dead pid with running tasks, finished
campaign, receipts across merged/gate_failed/failed, measured spend
THEN it asserts the exact emitted textfile lines, including the absence of a
`host` label, so both non-negotiable rules are enforced by tests and not only
by docs.

#### Scenario: dashboard contract test gates the dashboard

WHEN `tests/test_dashboard_contract.py` runs
THEN it fails if any dashboard query references a family outside contract v1,
and passes when the dashboard uses only the ten v1 families.

#### Scenario: make check runs the metrics tests

WHEN a contributor runs `make check`
THEN the `af-metrics-test` target runs the offline pytest suite alongside the
existing gates, still with no network access.

### Requirement: The contract is versioned and additive-only

The metric contract SHALL be published as **v1** in the docs, and the
collectors SHALL expose their contract version via `--version`. Within v1 the
contract SHALL change only additively; any change that renames a family,
removes a family, or adds/removes a label SHALL be a new contract version with
its own dashboard and docs entry, keeping v1 dashboards valid. The versioning
policy and troubleshooting guidance SHALL be documented in
`docs/campaign-monitoring-prometheus.md`.

#### Scenario: collectors report their contract version

WHEN a user runs `scripts/af-metrics.py --version` (or the `.sh` collector)
THEN it reports contract v1.

#### Scenario: additive change keeps v1 valid

WHEN a future change adds a new family or an optional extra metric
THEN contract v1 consumers (dashboard, docs, tests) stay valid, and a
label-breaking change is documented as a new contract version instead of
silently mutating v1.
