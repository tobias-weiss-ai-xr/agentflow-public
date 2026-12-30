"""Offline tests for scripts/af-metrics.py — the af metric contract v1.

Pins the collector's Prometheus text exposition against the ten v1 families
(docs/campaign-monitoring-prometheus.md) using fixture state dirs in
pytest's tmp_path — no network, no real campaign, stdlib + pytest only:

  * a state dir with a live af.pid + run-state.json (running task) yields
    af_campaign_active 1, af_campaign_uptime_seconds, the four
    af_campaign_tasks_total{status=...} series and af_worker_active_attempts;
  * a dead af.pid with a running task yields af_campaign_stale 1 and
    af_campaign_active 0/absent;
  * a dir WITHOUT run-state.json is never emitted;
  * no emitted sample ever carries a `host` label (rule 1: the scrape
    config adds it, never the collector);
  * family names are exactly the v1 list.

The collector is exercised end to end as a subprocess (AF_METRICS_ROOTS
points its state-root discovery at the fixtures; the exposition is read
from stdout — AF_METRICS_OUT is the shell wrapper's concern) and, where
cheaper, by importing its functions directly.
"""

import importlib.util
import json
import os
import re
import signal
import subprocess
import sys
import uuid
from collections import namedtuple
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parent.parent
METRICS_SCRIPT = REPO_ROOT / "scripts" / "af-metrics.py"

# The ten families of metric contract v1 (docs/campaign-monitoring-prometheus.md
# and tests/test_dashboard_contract.py keep the same list).
V1_FAMILIES = {
    "af_campaign_active",
    "af_campaign_uptime_seconds",
    "af_campaign_tasks_total",
    "af_campaign_attempts_total",
    "af_campaign_merged_total",
    "af_campaign_gate_failed_total",
    "af_campaign_failed_total",
    "af_campaign_spend_usd_total",
    "af_worker_active_attempts",
    "af_campaign_stale",
}

TASK_STATUSES = ("done", "running", "failed", "ready")

# Label sets per family: repo+campaign everywhere, `status` only on the
# run-state board, `worker` only on in-flight attempts — and never `host`.
ALLOWED_LABELS = {
    "af_campaign_active": {"repo", "campaign"},
    "af_campaign_uptime_seconds": {"repo", "campaign"},
    "af_campaign_tasks_total": {"repo", "campaign", "status"},
    "af_campaign_attempts_total": {"repo", "campaign"},
    "af_campaign_merged_total": {"repo", "campaign"},
    "af_campaign_gate_failed_total": {"repo", "campaign"},
    "af_campaign_failed_total": {"repo", "campaign"},
    "af_campaign_spend_usd_total": {"repo", "campaign"},
    "af_worker_active_attempts": {"repo", "campaign", "worker"},
    "af_campaign_stale": {"repo", "campaign"},
}

# Eye 1 of the collector needs /proc cmdline/environ of own processes.
PROC_INTROSPECTION = os.path.isdir("/proc") and os.access(
    "/proc/self/environ", os.R_OK
)

Sample = namedtuple("Sample", ("name", "labels", "value"))

SAMPLE_RE = re.compile(
    r"^(?P<name>[a-zA-Z_:][a-zA-Z0-9_:]*)(?:\{(?P<labels>[^}]*)\})?"
    r"\s+(?P<value>\S+)$"
)
LABEL_RE = re.compile(r'([a-zA-Z_][a-zA-Z0-9_]*)="((?:\\.|[^"\\])*)"')
TYPE_RE = re.compile(r"^# TYPE ([a-zA-Z_:][a-zA-Z0-9_:]*) ([a-zA-Z]+)$")


# ---------------------------------------------------------------- helpers ----


def parse_exposition(text):
    """Parse Prometheus text exposition -> (samples, {family: type})."""
    samples = []
    types = {}
    for raw in text.splitlines():
        line = raw.strip()
        if not line:
            continue
        if line.startswith("#"):
            m = TYPE_RE.match(line)
            if m:
                types[m.group(1)] = m.group(2)
            continue
        m = SAMPLE_RE.match(line)
        assert m, "unparseable exposition line: %r" % raw
        labels = dict(LABEL_RE.findall(m.group("labels") or ""))
        samples.append(Sample(m.group("name"), labels, m.group("value")))
    return samples, types


def run_collector(roots):
    """Run af-metrics.py with AF_METRICS_ROOTS=roots; return its stdout."""
    env = {
        "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
        "AF_METRICS_ROOTS": str(roots),
    }
    proc = subprocess.run(
        [sys.executable, str(METRICS_SCRIPT)],
        cwd=str(REPO_ROOT),
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert proc.returncode == 0, "af-metrics.py failed: %s" % proc.stderr
    return proc.stdout


def load_collector():
    """Import scripts/af-metrics.py as a module (its name has a hyphen)."""
    spec = importlib.util.spec_from_file_location(
        "af_metrics_under_test", METRICS_SCRIPT
    )
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def dead_pid():
    """A pid that cannot be alive: pid_max itself is never allocated."""
    try:
        return int(Path("/proc/sys/kernel/pid_max").read_text().strip())
    except (OSError, ValueError):
        proc = subprocess.Popen(["sleep", "300"])
        proc.kill()
        proc.wait()
        return proc.pid


def unique(prefix):
    return "%s-%s" % (prefix, uuid.uuid4().hex[:8])


# run-state.json board of a mid-flight campaign: 1 done, 2 running (on two
# different workers), 1 ready, no failures — 6 attempts in total.
RUNNING_TASKS = {
    "t1": {"state": "done", "attempts": 2},
    "t2": {"state": "running", "attempts": 1, "attempt_worker": "worker-a"},
    "t3": {"state": "running", "attempts": 3, "attempt_worker": "worker-b"},
    "t4": {"state": "ready", "attempts": 0},
}

DONE_TASKS = {
    "t1": {"state": "done", "attempts": 2},
    "t2": {"state": "done", "attempts": 1},
    "t3": {"state": "done", "attempts": 3},
}

# receipts/ fold: 1 merged, 1 gate_failed, 1 other-failed, 1.85 USD spend.
RECEIPTS = (("merged", 1500000), ("gate_failed", 250000), ("failed", 100000))


def write_state_dir(root, repo, campaign, pid, tasks, receipts=()):
    """Fixture state dir in the in-repo layout: <root>/<repo>/<campaign>."""
    sd = Path(root) / repo / campaign
    sd.mkdir(parents=True)
    (sd / "af.pid").write_text("%s\n" % pid)
    (sd / "run-state.json").write_text(json.dumps(tasks))
    if receipts:
        rd = sd / "receipts"
        rd.mkdir()
        for i, (outcome, cost_micros) in enumerate(receipts):
            (rd / ("receipt-%d.json" % i)).write_text(
                json.dumps(
                    {
                        "task": "t%d" % i,
                        "attempt": 1,
                        "worker": "worker-a",
                        "model": "some-model",
                        "wall_clock_s": 1.0,
                        "tokens": None,
                        "ts": 1,
                        "outcome": outcome,
                        "cost_micros": cost_micros,
                    }
                )
            )
    return sd


def campaign_samples(samples, campaign):
    return [s for s in samples if s.labels.get("campaign") == campaign]


def maybe(samples, name, campaign):
    return [
        s
        for s in samples
        if s.name == name and s.labels.get("campaign") == campaign
    ]


def one(samples, name, campaign):
    hits = maybe(samples, name, campaign)
    assert hits, "no %s series for campaign %r" % (name, campaign)
    assert len(hits) == 1, "expected one %s for %r, got %r" % (
        name,
        campaign,
        hits,
    )
    return hits[0]


def assert_v1_contract(samples):
    """Every sample: a v1 family, its documented label set, never `host`."""
    offenders = [s for s in samples if "host" in s.labels]
    assert not offenders, (
        "collector emitted a host label (rule 1: the scrape config owns it): %r"
        % offenders[:5]
    )
    for s in samples:
        assert s.name in V1_FAMILIES, "family %r is not in the v1 contract" % s.name
        assert set(s.labels) == ALLOWED_LABELS[s.name], (
            "label set drift on %s: %r (expected %r)"
            % (s.name, sorted(s.labels), sorted(ALLOWED_LABELS[s.name]))
        )
        float(s.value)  # sample values are numeric


# ---------------------------------------------------------------- fixtures ----


@pytest.fixture
def fake_af_run(tmp_path):
    """Factory: spawn a process whose /proc entry looks like `af run`.

    Discovery eye 1 matches on the cmdline (an `af` program plus a `run`
    token) and reads AF_STATE_DIR/AF_REPO_DIR from the process environment,
    so a tiny `af` shell script invoked as `af run` is indistinguishable
    from the real orchestrator for the collector — no real binary needed.
    """
    procs = []

    def _spawn(state_dir, repo_dir):
        bin_dir = tmp_path / "bin"
        bin_dir.mkdir(exist_ok=True)
        helper = bin_dir / "af"
        helper.write_text(
            "#!/bin/sh\n# test double for `af run`\nwhile :; do sleep 1; done\n"
        )
        helper.chmod(0o755)
        proc = subprocess.Popen(
            [str(helper), "run"],
            cwd=str(repo_dir),
            env={
                "PATH": os.environ.get("PATH", "/usr/bin:/bin"),
                "AF_STATE_DIR": str(state_dir),
                "AF_REPO_DIR": str(repo_dir),
            },
            start_new_session=True,
        )
        procs.append(proc)
        return proc

    yield _spawn

    for proc in procs:
        if proc.poll() is None:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except OSError:
                proc.kill()
        proc.wait(timeout=30)


# ------------------------------------------------- end-to-end (subprocess) ----


@pytest.mark.skipif(
    not PROC_INTROSPECTION, reason="needs /proc process introspection"
)
# spec: observability/active-means-a-live-af-run-process-staleness-is-explicit#live-run-reports-active-not-stale
# spec: observability/metric-contract-v1-defines-exactly-ten-families#every-series-carries-repo-and-campaign
def test_live_campaign_is_active(tmp_path, fake_af_run):
    """Live af.pid + run-state.json -> active 1, uptime, board, workers."""
    root = tmp_path / "roots"
    repo = unique("repo")
    campaign = "state-%s" % unique("live")
    (root / repo).mkdir(parents=True)
    proc = fake_af_run(root / repo / campaign, root / repo)
    write_state_dir(root, repo, campaign, proc.pid, RUNNING_TASKS, RECEIPTS)

    out = run_collector(root)
    samples, _ = parse_exposition(out)
    assert_v1_contract(samples)
    assert campaign_samples(samples, campaign), (
        "live campaign %r was not discovered (proc eye)" % campaign
    )

    active = one(samples, "af_campaign_active", campaign)
    assert active.value == "1"
    assert active.labels == {"repo": repo, "campaign": campaign}

    uptime = one(samples, "af_campaign_uptime_seconds", campaign)
    assert 0 <= float(uptime.value) < 600

    board = {
        s.labels["status"]: s.value
        for s in maybe(samples, "af_campaign_tasks_total", campaign)
    }
    assert set(board) == set(TASK_STATUSES), board
    assert board == {"done": "1", "running": "2", "failed": "0", "ready": "1"}

    workers = {
        s.labels["worker"]: s.value
        for s in maybe(samples, "af_worker_active_attempts", campaign)
    }
    assert workers == {"worker-a": "1", "worker-b": "1"}

    assert one(samples, "af_campaign_attempts_total", campaign).value == "6"
    assert one(samples, "af_campaign_merged_total", campaign).value == "1"
    assert (
        one(samples, "af_campaign_gate_failed_total", campaign).value == "1"
    )
    assert one(samples, "af_campaign_failed_total", campaign).value == "1"
    assert (
        one(samples, "af_campaign_spend_usd_total", campaign).value
        == "1.850000"
    )
    assert maybe(samples, "af_campaign_stale", campaign) == []


# spec: observability/active-means-a-live-af-run-process-staleness-is-explicit#dead-pid-with-running-tasks-is-stale
def test_dead_pid_with_running_task_is_stale(tmp_path):
    """Dead af.pid + Running task -> stale 1, active 0/absent (rule 2)."""
    root = tmp_path / "roots"
    repo = unique("repo")
    campaign = "state-%s" % unique("stale")
    write_state_dir(root, repo, campaign, dead_pid(), RUNNING_TASKS, RECEIPTS)

    out = run_collector(root)
    samples, _ = parse_exposition(out)
    assert_v1_contract(samples)
    assert campaign_samples(samples, campaign), (
        "stale campaign %r was not discovered (state roots)" % campaign
    )

    assert one(samples, "af_campaign_stale", campaign).value == "1"
    actives = maybe(samples, "af_campaign_active", campaign)
    assert not actives or all(s.value == "0" for s in actives), actives

    # the board and uptime survive the dead orchestrator
    board = {
        s.labels["status"]: s.value
        for s in maybe(samples, "af_campaign_tasks_total", campaign)
    }
    assert board["running"] == "2"
    assert 0 <= float(one(samples, "af_campaign_uptime_seconds", campaign).value)


# spec: observability/active-means-a-live-af-run-process-staleness-is-explicit#finished-campaign-disappears-from-active
def test_finished_campaign_disappears_from_active(tmp_path):
    """Dead af.pid + all-tasks-done -> NO af_campaign_active series at all.

    Contract: a finished campaign disappears rather than reporting 0 as a
    live value; only a live (1) or stale (0 + af_campaign_stale 1) campaign
    carries the series.
    """
    root = tmp_path / "roots"
    repo = unique("repo")
    campaign = "state-%s" % unique("done")
    write_state_dir(root, repo, campaign, dead_pid(), DONE_TASKS, RECEIPTS)

    out = run_collector(root)
    samples, _ = parse_exposition(out)
    assert_v1_contract(samples)
    actives = maybe(samples, "af_campaign_active", campaign)
    assert not actives, (
        "finished campaign must disappear from af_campaign_active, got %r"
        % actives
    )
    assert not maybe(samples, "af_campaign_stale", campaign), (
        "a finished campaign is not stale (no running tasks)"
    )
    # Not discovered at all: a dead-pid dir without running tasks is skipped
    # by the roots scan (only stale/finished-but-stuck campaigns render), so
    # the finished campaign emits NOTHING — it disappeared, board included.
    assert not campaign_samples(samples, campaign), (
        "finished campaign %r still emits series: %r"
        % (campaign, campaign_samples(samples, campaign)[:5])
    )


# spec: observability/contract-v1-has-a-public-phase-a-repo-layout#make-check-runs-the-metrics-tests
def test_make_check_runs_the_metrics_tests():
    """`make check` (and the dedicated af-metrics-test target) run BOTH
    metric contract test files, so a contract change cannot merge untested."""
    makefile = open(os.path.join(os.path.dirname(__file__), "..", "Makefile")).read()
    assert "tests/test_af_metrics.py" in makefile, (
        "make check no longer runs the collector contract tests"
    )
    assert "tests/test_dashboard_contract.py" in makefile, (
        "make check no longer runs the dashboard contract test"
    )


def test_dirs_without_run_state_json_are_never_emitted(tmp_path):
    """A dir qualifies only with BOTH af.pid and run-state.json."""
    root = tmp_path / "roots"
    repo = unique("repo")
    ok = write_state_dir(
        root, repo, "state-%s" % unique("ok"), dead_pid(), RUNNING_TASKS
    )
    nojson = root / repo / ("state-%s" % unique("nojson"))
    nojson.mkdir(parents=True)
    (nojson / "af.pid").write_text("%d\n" % dead_pid())
    nopid = root / repo / ("state-%s" % unique("nopid"))
    nopid.mkdir()
    (nopid / "run-state.json").write_text(json.dumps(RUNNING_TASKS))
    plain = root / repo / "not-a-state-dir"
    plain.mkdir()

    out = run_collector(root)
    samples, _ = parse_exposition(out)
    assert_v1_contract(samples)

    campaigns = {s.labels.get("campaign") for s in samples}
    for never in (nojson.name, nopid.name, plain.name):
        assert never not in campaigns, "emitted a non-state dir: %r" % never
    # ... while the qualifying sibling is: the collector really ran.
    assert ok.name in campaigns


@pytest.mark.skipif(
    not PROC_INTROSPECTION, reason="needs /proc process introspection"
)
# spec: observability/metric-contract-v1-defines-exactly-ten-families
# spec: observability/metric-contract-v1-defines-exactly-ten-families#status-appears-only-on-the-tasks-family-in-the-pinned-values
# spec: observability/metric-contract-v1-defines-exactly-ten-families#worker-appears-only-on-af-worker-active-attempts
# spec: observability/metric-contract-v1-defines-exactly-ten-families#phase-b-emitter-is-contract-identical
# spec: observability/the-collector-emits-no-host-label
# spec: observability/the-collector-emits-no-host-label#collector-output-contains-no-host-label
# spec: observability/contract-v1-has-a-public-phase-a-repo-layout#offline-tests-pin-the-contract
def test_family_names_are_exactly_the_v1_list(tmp_path, fake_af_run):
    """One pass over live + stale + junk: only the ten v1 families, no host."""
    root = tmp_path / "roots"
    repo = unique("repo")
    live = "state-%s" % unique("live")
    (root / repo).mkdir(parents=True)
    proc = fake_af_run(root / repo / live, root / repo)
    write_state_dir(root, repo, live, proc.pid, RUNNING_TASKS, RECEIPTS)
    write_state_dir(
        root, repo, "state-%s" % unique("stale"), dead_pid(), RUNNING_TASKS
    )
    nojson = root / repo / ("state-%s" % unique("nojson"))
    nojson.mkdir()
    (nojson / "af.pid").write_text("%d\n" % dead_pid())

    out = run_collector(root)
    samples, types = parse_exposition(out)
    assert_v1_contract(samples)

    families = {s.name for s in samples}
    assert families <= V1_FAMILIES, sorted(families - V1_FAMILIES)
    # the two canonical scenarios produce every documented family
    assert families == V1_FAMILIES, sorted(V1_FAMILIES - families)
    # the exposition header declares exactly those families, as gauges
    assert set(types) == V1_FAMILIES, sorted(V1_FAMILIES ^ set(types))
    assert set(types.values()) == {"gauge"}


# spec: observability/the-contract-is-versioned-and-additive-only
# spec: observability/the-contract-is-versioned-and-additive-only#collectors-report-their-contract-version
def test_type_header_is_exactly_v1(tmp_path):
    """With no discoverable state dirs, the exposition is help/type only."""
    out = run_collector(tmp_path)  # empty root: nothing to discover
    _, types = parse_exposition(out)
    assert set(types) == V1_FAMILIES, sorted(V1_FAMILIES ^ set(types))
    assert set(types.values()) == {"gauge"}


# ----------------------------------------------------- imported functions ----


# spec: observability/active-means-a-live-af-run-process-staleness-is-explicit
def test_render_active_vs_stale(tmp_path):
    """render(): live pid -> active 1 (no stale); dead pid -> stale 1."""
    mod = load_collector()
    root = tmp_path / "roots"
    sd = write_state_dir(
        root, "myrepo", "state-x", dead_pid(), RUNNING_TASKS, RECEIPTS
    )
    base = 'repo="myrepo",campaign="state-x"'

    live = mod.render(str(sd), str(os.getpid()), 7)
    assert "af_campaign_active{%s} 1" % base in live
    assert "af_campaign_uptime_seconds{%s} 7" % base in live
    assert 'af_campaign_tasks_total{%s,status="running"} 2' % base in live
    assert 'af_campaign_tasks_total{%s,status="failed"} 0' % base in live
    assert 'af_worker_active_attempts{%s,worker="worker-a"} 1' % base in live
    assert not any(l.startswith("af_campaign_stale") for l in live)

    dead = mod.render(str(sd), str(dead_pid()), None)
    assert "af_campaign_active{%s} 0" % base in dead
    assert "af_campaign_stale{%s} 1" % base in dead
    assert not any(l.startswith("af_campaign_uptime_seconds") for l in dead)

    for line in live + dead:
        name = line.split("{", 1)[0].split(" ", 1)[0]
        assert name in V1_FAMILIES, name
        assert "host=" not in line, line


def test_render_without_run_state_json_emits_nothing(tmp_path):
    """No (or empty/corrupt) run-state.json -> no series at all."""
    mod = load_collector()
    sd = tmp_path / "roots" / "myrepo" / "state-y"
    sd.mkdir(parents=True)
    (sd / "af.pid").write_text("%d\n" % os.getpid())
    pid = str(os.getpid())

    assert mod.render(str(sd), pid, 1) == []  # file missing
    (sd / "run-state.json").write_text("{}")
    assert mod.render(str(sd), pid, 1) == []  # empty board
    (sd / "run-state.json").write_text("{not json")
    assert mod.render(str(sd), pid, 1) == []  # torn/corrupt file


def test_state_dirs_from_roots_requires_both_files(tmp_path, monkeypatch):
    """State-root discovery: only dirs with af.pid AND run-state.json."""
    root = tmp_path / "roots"
    sd = write_state_dir(root, "myrepo", "state-x", dead_pid(), RUNNING_TASKS)
    sibling = root / "myrepo" / "state-nojson"
    sibling.mkdir()
    (sibling / "af.pid").write_text("1\n")

    monkeypatch.setenv("AF_METRICS_ROOTS", str(root))
    mod = load_collector()
    assert mod.state_dirs_from_roots() == [os.path.realpath(str(sd))]


# ------------------------------------------------ robustness (bug hunt fixes) ----

MALFORMED_TASKS = {
    "t1": {"state": "running", "attempts": "many"},  # non-numeric attempts
}


def test_malformed_attempts_do_not_blank_the_textfile(tmp_path):
    """Regression: int('many') raised and dropped ALL output for the minute.
    The malformed campaign must still render every v1 family (attempts folded
    to 0) and healthy campaigns must be unaffected."""
    write_state_dir(tmp_path, "repo1", "healthy-campaign", dead_pid(), RUNNING_TASKS)
    write_state_dir(tmp_path, "repo1", "malformed-campaign", dead_pid(), MALFORMED_TASKS)
    out = run_collector(tmp_path)
    samples, types = parse_exposition(out)
    assert_v1_contract(samples)
    assert set(types) == V1_FAMILIES
    healthy = campaign_samples(samples, "healthy-campaign")
    assert any(
        s.name == "af_campaign_active" and s.value == "0" for s in healthy
    )
    assert_v1_contract(healthy)
    malformed = campaign_samples(samples, "malformed-campaign")
    assert one(malformed, "af_campaign_attempts_total", "malformed-campaign").value == "0"
    assert any(s.name == "af_campaign_active" for s in malformed)


def test_poisoned_campaign_isolation(tmp_path, monkeypatch, capsys):
    """Regression: one state dir raising inside render() must not lose the
    healthy campaigns' lines (per-state-dir isolation in both passes)."""
    write_state_dir(tmp_path, "repo1", "healthy-campaign", dead_pid(), RUNNING_TASKS)
    write_state_dir(tmp_path, "repo1", "poisoned-campaign", dead_pid(), RUNNING_TASKS)
    monkeypatch.setenv("AF_METRICS_ROOTS", str(tmp_path))
    mod = load_collector()
    real_render = mod.render

    def flaky(sd, pid, uptime, repo=None):
        if str(sd).endswith("poisoned-campaign"):
            raise RuntimeError("boom")
        return real_render(sd, pid, uptime, repo)

    monkeypatch.setattr(mod, "render", flaky)
    mod.main([])
    out = capsys.readouterr().out
    samples, _ = parse_exposition(out)
    assert campaign_samples(samples, "healthy-campaign"), "healthy lines lost"
    assert not campaign_samples(samples, "poisoned-campaign"), "poisoned rendered"


def test_af_metrics_sh_bounds_err_side_file():
    """Regression: ${OUT}.err used to append forever on repeated failures."""
    sh = (REPO_ROOT / "scripts" / "af-metrics.sh").read_text()
    assert ': > "${OUT}.err"' in sh, "collector must truncate .err at run start"


# spec: observability/active-means-a-live-af-run-process-staleness-is-explicit#last-textfile-survives-af-exit
def test_textfile_is_replaced_never_deleted(tmp_path):
    """The wrapper only ever ATOMICALLY REPLACES the textfile — af's side of
    'the last textfile survives af exit': node_exporter's staleness signal
    relies on the file persisting, so no af code path may remove it (the
    stale rule reads a textfile written while the campaign was alive)."""
    sh = REPO_ROOT / "scripts" / "af-metrics.sh"
    out = tmp_path / "af_campaigns.prom"
    out.write_text("# a previous run's textfile\n")
    env = dict(
        os.environ,
        AF_METRICS_OUT=str(out),
        AF_METRICS_ROOTS=str(tmp_path / "no-roots-here"),
    )
    subprocess.run(
        ["bash", str(sh)], env=env, capture_output=True, timeout=60, check=True
    )
    assert out.is_file(), "the textfile must survive a collector run"
    sh_text = sh.read_text()
    assert 'rm -f "$OUT"' not in sh_text and 'rm -rf "$OUT"' not in sh_text, (
        "the wrapper must never delete the textfile itself"
    )
    # the only rm targets are the temp file and the .err side file
    for line in sh_text.splitlines():
        if "rm " in line:
            assert "$tmp" in line or "OUT}.err" in line, line


SH_PUSH = REPO_ROOT / "scripts" / "af-metrics-push.sh"


def test_push_script_is_sanitized_and_bounded():
    """The public push companion carries no secrets, no host specifics, and
    bounds ${OUT}.push.err."""
    txt = SH_PUSH.read_text()
    assert "172.25" not in txt and "hrz" not in txt and "afpush" not in txt, (
        "sanitized push script must not hardcode host/credential specifics"
    )
    assert 'AF_METRICS_PUSH_URL' in txt and 'AF_METRICS_PUSH_CRED' in txt
    assert ': > "${OUT}.push.err"' in txt, "push script must bound its side-file"


def test_push_script_noop_when_unconfigured():
    proc = subprocess.run(["bash", str(SH_PUSH)], env={"PATH": "/usr/bin:/bin"})
    assert proc.returncode == 0


def test_push_script_endpoint_down_still_exit_zero(tmp_path):
    out = tmp_path / "af.prom"
    out.write_text('af_campaign_active{repo="r",campaign="c"} 1\n')
    cred = tmp_path / "cred"
    cred.write_text("user:pass")
    # port 1 is closed -> curl fails
    env = {
        "PATH": "/usr/bin:/bin",
        "AF_METRICS_OUT": str(out),
        "AF_METRICS_PUSH_URL": "http://127.0.0.1:1/nope",
        "AF_METRICS_PUSH_CRED": str(cred),
    }
    proc = subprocess.run(["bash", str(SH_PUSH)], env=env)
    assert proc.returncode == 0, "push must never fail the cron"
    err = tmp_path / "af.prom.push.err"
    assert err.is_file()
    assert err.stat().st_size < 4096, "side-file must stay bounded"


def test_push_script_body_is_byte_identical(tmp_path):
    """The pushed body is exactly the textfile — the transport rewrites
    nothing (contract v1 unaffected by the transport)."""
    import http.server
    import socketserver
    import threading

    captured = {}

    class Handler(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            n = int(self.headers.get("Content-Length", "0"))
            captured["body"] = self.rfile.read(n)
            self.send_response(200)
            self.end_headers()

        def log_message(self, *a):
            pass

    class Server(socketserver.TCPServer):
        allow_reuse_address = True

    srv = Server(("127.0.0.1", 0), Handler)
    thread = threading.Thread(target=srv.serve_forever, daemon=True)
    thread.start()
    try:
        payload = (
            '# HELP af_campaign_active 1 while the campaign\'s af run is alive.\n'
            '# TYPE af_campaign_active gauge\n'
            'af_campaign_active{repo="r",campaign="c"} 1\n'
        )
        out = tmp_path / "af.prom"
        out.write_bytes(payload.encode())
        cred = tmp_path / "cred"
        cred.write_text("user:pass")
        env = {
            "PATH": "/usr/bin:/bin",
            "AF_METRICS_OUT": str(out),
            "AF_METRICS_PUSH_URL": "http://127.0.0.1:%d/x" % srv.server_address[1],
            "AF_METRICS_PUSH_CRED": str(cred),
        }
        proc = subprocess.run(["bash", str(SH_PUSH)], env=env)
        assert proc.returncode == 0
        assert captured.get("body") == payload.encode(), "body must be byte-identical"
    finally:
        srv.shutdown()
        thread.join(timeout=5)
