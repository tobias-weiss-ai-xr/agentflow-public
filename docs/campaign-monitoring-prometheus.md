# Campaign monitoring with Prometheus + Grafana

`af status` answers "where is my campaign now" on the host you are sitting
on. This page is for the other case: **cross-host, always-on monitoring** —
a fleet of af hosts, a central Prometheus, one Grafana dashboard, and an
alert when a campaign dies mid-flight instead of finishing.

The chain is deliberately boring:

```
scripts/af-metrics.py          reads run-state.json / af.pid / receipts/
        │                       (read-only — it never touches the campaign)
        └─> af-metrics.sh       writes <textfile-dir>/af_campaigns.prom
                │               (atomic: mktemp + mv, never a partial file)
                └─> node_exporter   serves the file at :9100/metrics
                        │           (it keeps serving the LAST file after af exits)
                        └─> Prometheus  scrapes every 30 s, adds the host label
                                └─> Grafana    monitoring/grafana/agentflow-campaigns.json
```

Everything below is pinned by the **metric contract v1** — a frozen,
versioned table of ten metric families that every emitting component must
produce identically (the Python collector today, the planned native
`af metrics` subcommand later). The contract, not the collector, is the
public API: dashboards and docs survive an emitter swap untouched.

The collector is intentionally boring and defensive: both shell wrappers
bound their error side-files (${OUT}.err / ${OUT}.push.err are truncated at
the start of every run, so a persistent outage never grows them without
limit), and a single malformed state dir can never blank the whole minute's
exposition (per-state-dir rendering is isolated). A failed collector run
keeps the previous textfile in place — you never go dark on a transient botch.

## Two transports

### A — direct scrape (fixed-IP hosts): `af-metrics.sh` → node_exporter

```
af-metrics.py --(atomic write)--> <textfile-dir>/af_campaigns.prom --> node_exporter :9100/metrics
        └─> Prometheus scrapes every 30 s, adds the `host` label
```

Works whenever the host has a stable address Prometheus can reach.

### B — push (hosts without a fixed IP): `af-metrics-push.sh` → pushgateway

For a DHCP laptop that moves between home and campus, direct scraping does
not work. Ship the same textfile over any network that happens to exist:

```
af-metrics.py ──> af-metrics.sh ──> af_campaigns.prom
                                          │
                    af-metrics-push.sh    │  pushes the file byte-for-byte
                        │                    (job/instance labels in the URL)
                        └─> pushgateway :9091  -- scraped locally by Prometheus --
```

`scripts/af-metrics-push.sh` is fully environment-driven and ships with no
secrets or host specifics anywhere in it:

| Env var | Meaning |
|---|---|
| `AF_METRICS_OUT` | textfile to push (default `/var/lib/node_exporter/textfile/af_campaigns.prom`) |
| `AF_METRICS_PUSH_URL` | full pushgateway target incl. labels, e.g. `http://gw:9091/metrics/job/af-agent/instance/<host>` |
| `AF_METRICS_PUSH_CRED` | path to a `user:password` file (default `/root/.af-push-http.txt`) |

It never fails the cron (exit 0 whatever happens; failures land in the
bounded `*.push.err`), and does nothing at all when `AF_METRICS_PUSH_URL`
is unset, so one cron line works for every host in the fleet. If the
scrape-side pushgateway job uses `honor_labels: true` with a static `host`
label (as the reference config in this repo's fleet does), the dashboard's
`host` template variable keeps working unchanged — the pushed series carry
the same `host` value as any directly-scraped one.

## Metric reference — contract v1

| Family | Labels | Meaning |
|---|---|---|
| `af_campaign_active` | `repo`, `campaign` | 1 while the campaign's `af run` process is alive |
| `af_campaign_uptime_seconds` | `repo`, `campaign` | af.pid mtime → now |
| `af_campaign_tasks_total` | `repo`, `campaign`, `status∈{done,running,failed,ready}` | run-state board |
| `af_campaign_attempts_total` | `repo`, `campaign` | attempts across tasks |
| `af_campaign_merged_total` | `repo`, `campaign` | receipts with outcome merged |
| `af_campaign_gate_failed_total` | `repo`, `campaign` | receipts with outcome gate_failed |
| `af_campaign_failed_total` | `repo`, `campaign` | other terminal-but-failed receipts |
| `af_campaign_spend_usd_total` | `repo`, `campaign` | measured provider spend (USD) |
| `af_worker_active_attempts` | `repo`, `campaign`, `worker` | in-flight attempts per worker |
| `af_campaign_stale` | `repo`, `campaign` | 1 when af.pid is dead but run-state still shows running tasks |

Label semantics:

- **Every family carries `repo` and `campaign`.** Those two labels identify
  a campaign series everywhere in the dashboard and in PromQL.
- **`status` appears only on `af_campaign_tasks_total`** and only with the
  four values `done`, `running`, `failed`, `ready` — the run-state board,
  always exposed as four series (zeros included, so a green campaign reads
  `status="failed" 0`, not "no series").
- **`worker` appears only on `af_worker_active_attempts`** — one series per
  worker that currently has an attempt in flight. Workers with no live work
  have no series.
- **All ten families are gauges**, including the `*_total` ones: they are
  point-in-time snapshots of on-disk state, not monotonically increasing
  counters. Do not apply `rate()`/`increase()`; use the value as-is (the
  dashboard does). `af_campaign_spend_usd_total` is the sum of *measured*
  `cost_micros` across the campaign's receipts — what providers actually
  reported, not declared prices.
- Label values are derived from the state dir: `campaign` is the state
  dir's basename (`state-<name>` stays `state-<name>` in the in-repo
  layout), `repo` is `AF_REPO_DIR`'s basename when the collector can read
  it from the live process environment, else best-effort from the layout
  (see `repo_of()` in `scripts/af-metrics.py`).

**Versioning.** The contract is published as **v1**; the collectors report
it (`scripts/af-metrics.py --version` → v1). Within v1 the contract changes
only **additively** (a new family or an optional extra metric keeps every
v1 dashboard, doc and test valid). Anything that renames a family, removes
one, or adds/removes a label is a **new contract version** with its own
dashboard and docs entry — v1 is never silently mutated.

## The two non-negotiable rules

### Rule 1 — the collector emits no `host` label

The collector never writes a `host` label. Host identity is attached by the
**Prometheus scrape configuration**, one `host` label per scrape job. This
is what keeps a multi-host fleet from colliding: two hosts running the same
`repo`/`campaign` labels would otherwise fight over one identical label set
(Prometheus would churn the series between them). With the label on the
scrape side, each host's series are distinct and no collector needs
host-awareness.

The Grafana dashboard leans on exactly that: its host template variable is

```
label_values(af_campaign_active, host)
```

filled from the *scraped* series — so the same dashboard works on any host
without per-host collector configuration, and the variable lists only hosts
that actually run af campaigns.

### Rule 2 — "active" means a live `af run` process

`af_campaign_active` is `1` exactly while the campaign's `af run` process
is alive (the pid in `af.pid`). Consequences, all deliberate:

- **A finished campaign disappears.** Once `af run` has exited cleanly, the
  collector emits no series for it — there is no `af_campaign_active 0`
  pretending to be a live value. Prometheus drops the series as stale after
  ~5 minutes of no samples; that is the designed "this campaign is over"
  signal.
- **A dead pid with Running tasks is stale, not active.** A state dir whose
  `af.pid` names a dead process while the run-state board still shows
  `running` tasks reports `af_campaign_stale 1` (and `af_campaign_active
  0`): the campaign is genuinely stuck — killed, OOM'd, rebooted underneath
  — and never silently "active".

The minimal alert is the stale family, held for a couple of collection
rounds so one flaky pass cannot page you:

```yaml
- alert: AfCampaignStale
  expr: af_campaign_stale == 1
  for: 2m
  labels:
    severity: warning
```

### Why the textfile path is the right shape

`af` is a CLI orchestrator, not a daemon: there is no `/metrics` endpoint
that could stay up while the campaign runs and vanish when it dies — which
is precisely what you do NOT want here. node_exporter **keeps serving the
last textfile after af exits**, so the final board (merged/failed counts,
spend, and the stale verdict on the next collector pass) survives the
process. Persistence of the file, not liveness of a process, is what the
staleness signal relies on — and it is why any future native emitter must
still persist a textfile (or run as an always-on sidecar) instead of
depending on `af` staying alive.

Trade-off to know: the collector runs about once a minute, Prometheus
scrapes every 30 s, so values lag the process by up to one collector
interval. Between af exiting and the next collector pass, node_exporter
serves the last snapshot — with `active 1` still on it. Staleness becomes
visible at the next write; it never goes undetected.

## Install (per af host)

The collector needs two things: a place to write the textfile (the
node_exporter textfile directory) and reachability of the state dirs. It
discovers campaigns with two independent eyes:

1. **Live processes** — every `af run` process in `/proc` (state dir from
   `AF_STATE_DIR` in its environment, or a scan of its cwd). Root can read
   any user's process environment; run as the campaign's own user if all
   campaigns share one.
2. **State roots** — `$AF_METRICS_ROOTS` (colon-separated), visited even
   when `/proc` misses the process. This is the eye that catches *stale*
   campaigns. It handles the in-repo (`<repo>/state-<campaign>`), nested
   (`<root>/<repo>/af-campaigns/<x>`) and XDG
   (`~/.local/state/agentflow/…`) layouts; a dir qualifies by carrying both
   `af.pid` and `run-state.json`.

### node_exporter textfile directory

Create the directory and point node_exporter's textfile collector at it:

```sh
sudo install -d -m 0755 /var/lib/node_exporter/textfile
# node_exporter invocation (unit file, container, or bare command):
node_exporter --collector.textfile.directory=/var/lib/node_exporter/textfile
```

The wrapper writes `af_campaigns.prom` there atomically (`mktemp` + `mv`,
mode `0644`), so node_exporter never reads a partial file, and a Python
failure degrades to an explanatory comment line — the cron job never fails
and never poisons the exporter.

### Option A — cron (every minute)

`/etc/cron.d/af-metrics`, run as root:

```cron
AF_METRICS_ROOTS=/home/you/git:/home/you/.local/state/agentflow
* * * * * root /opt/agentflow/scripts/af-metrics.sh
```

Environment knobs (both optional):

| Variable | Default | Meaning |
|----------|---------|---------|
| `AF_METRICS_OUT` | `/var/lib/node_exporter/textfile/af_campaigns.prom` | textfile destination |
| `AF_METRICS_ROOTS` | `$HOME/git:$HOME/.local/state/agentflow:$HOME/af-campaigns` | state-dir roots to scan |

Under root cron, `$HOME` is root's — set `AF_METRICS_ROOTS` explicitly to
where the campaigns actually live (as above).

### Option B — systemd service + timer

`/etc/systemd/system/af-metrics.service`:

```ini
[Unit]
Description=agentflow campaign metrics -> node_exporter textfile

[Service]
Type=oneshot
# root so the /proc eye can read every user's af run environments
User=root
Environment=AF_METRICS_ROOTS=/home/you/git:/home/you/.local/state/agentflow
ExecStart=/opt/agentflow/scripts/af-metrics.sh
```

`/etc/systemd/system/af-metrics.timer`:

```ini
[Unit]
Description=Run af-metrics every minute

[Timer]
OnCalendar=*-*-* *:*:00
Persistent=true

[Install]
WantedBy=timers.target
```

Enable and start the timer (not the service):

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now af-metrics.timer
systemctl list-timers af-metrics.timer      # next run, last result
```

Ready-made copies of both alternatives live in
`monitoring/examples/` (`af-metrics.cron`, `af-metrics.service`,
`af-metrics.timer`).

## Prometheus scrape config

One job per af host. Job-name convention: **`<host>_node_exporter`**; the
`host` label is set in `static_configs` — never by the collector (rule 1):

```yaml
scrape_configs:
  # one entry per af host — repeat per host, one label each
  - job_name: build01_node_exporter
    scrape_interval: 30s
    static_configs:
      - targets: ["build01:9100"]     # node_exporter on the af host
        labels:
          host: build01               # <- the host label lives HERE
```

- `scrape_interval: 30s` keeps the board reasonably fresh between the
  collector's ~1-minute writes; the af series inherit the job's interval.
- Every series this job ingests — the `af_campaign_*`/`af_worker_*`
  families from the textfile plus the usual `node_*` metrics — carries
  `host=build01`. Adding a second af host is a second block with its own
  `job_name`/`host`; series never collide because the label sets differ.
- A complete example file ships at `monitoring/examples/prometheus-af.yml`.

## Grafana dashboard

1. Grafana → **Dashboards → New → Import**, upload
   `monitoring/grafana/agentflow-campaigns.json`.
2. On import, map the dashboard's `${DS_PROMETHEUS}` datasource variable to
   your Prometheus datasource. The dashboard is datasource-agnostic by
   design — no datasource is hardcoded; internal installs can instead bake
   in a UID by regenerating with `scripts/gen-dashboard-agentflow.py`.
3. The **host** variable fills itself from
   `label_values(af_campaign_active, host)` — no manual host list to
   maintain. It lists exactly the hosts currently scraping af campaigns.

Every query in the dashboard references only the ten v1 families, so it
stays valid across contract-compatible emitters (the offline test
`tests/test_dashboard_contract.py` enforces that on every change).

## Troubleshooting

**`node_textfile_scrape_error{...} 1`** — node_exporter failed to parse the
textfile. In order: check the file is readable by the node_exporter user
(the wrapper writes mode `0644`); check the filename ends in `.prom`; run
the collector by hand and read the output:

```sh
AF_METRICS_ROOTS=/home/you/git python3 scripts/af-metrics.py
curl -s localhost:9100/metrics | grep -E 'node_textfile|af_campaign_active'
```

Parse failures leave a trail in `${AF_METRICS_OUT}.err` and degrade to a
comment line — a *missing* `af_campaign_*` series after an error usually
means the last good file was replaced by a help-only one.

**No `af_campaign_*` series at all — and the file contains only `# HELP` /
`# TYPE` lines.** That is **correct**: the collector emits series only for
live campaigns (plus genuinely stuck ones). A help-only file means "no live
campaign on this host" — missing series is the finished-campaign signal,
not a fault. Prometheus additionally marks the series stale (~5 min after
the last sample) and queries stop returning them, which is exactly the
"campaign over" behavior of rule 2.

**The campaign runs but never shows up.** The two eyes missed it: the
collector's user cannot read the state dir or the process environment (run
as root, or as the campaign's user), or `AF_METRICS_ROOTS` does not cover
the layout. Verify by hand with the command above — the state dir must
contain both `af.pid` and `run-state.json` to qualify.

**`af_campaign_stale 1`.** The pid in `af.pid` is dead while the board
still shows `running` tasks. Diagnose on the host:

```sh
af status                     # board + which tasks claim to be running
cat <state>/af.pid; ps -p $(cat <state>/af.pid)   # confirm the pid is gone
tail -50 <state>/campaign.log                       # how it died
```

Typical causes: `kill -9`, OOM, a reboot under the run. Recovery is the
normal af path — `af run` resumes crash-safe from the persisted state, or
`af clean --dry-run` sweeps orphaned worktrees if you would rather start
over. Do not delete the state dir to "clear" the alert: that also deletes
the receipts (the spend history) and the archived branches.

**`host` variable empty in Grafana.** Either no host currently has a live
campaign (see above — the variable is filled from
`label_values(af_campaign_active, host)`), or the scrape job is missing
its `host` label (rule 1: it belongs in `static_configs` labels, not in
the collector). Check with
`count by (host) (af_campaign_active)` in Prometheus.

## See also

- [README — Campaign monitoring](../README.md#campaign-monitoring) — the
  read-only CLI (`af status`, `af attach`, `af cost`, `af stop`) for one
  campaign on one host.
- `docs/superpowers/specs/2026-12-03-observability-capability-design.md` —
  the approved design behind contract v1.
- `openspec/specs/` (`observability` capability) — the normative spec of
  the ten families and the two rules.
