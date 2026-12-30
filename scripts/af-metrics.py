#!/usr/bin/env python3
"""af-metrics.py — emit agentflow campaign/worker Prometheus textfile metrics.

Read only daemon state (run-state.json, af.pid, receipts/) inside the state
dirs of RUNNING af campaigns on this host. Never touches the campaigns.

Metric contract v1 (docs/campaign-monitoring-prometheus.md); `--version`
reports it. Two non-negotiable rules:
  1. the collector emits NO `host` label — the Prometheus scrape config
     adds one `host` per scrape job (keeps multi-host series distinct);
  2. active = a live `af run` process; a dead af.pid with Running tasks
     in run-state.json is genuinely stuck -> af_campaign_stale 1.

Discovery (two independent eyes):
  1. LIVE PROCESSES — every `af run` process in /proc (root can read any
     user's environ). State dir from AF_STATE_DIR in environ, else a scan of
     the process cwd for the classic layout; active while the pid file lives.
  2. STATE ROOTS ($AF_METRICS_ROOTS, colon-separated) — visited even when
     /proc misses the process. A state dir with a DEAD af.pid but Running
     tasks in run-state.json is genuinely stuck -> af_campaign_stale 1.

No flags are needed for collection: the environment drives it (see
`--help`), so scripts/af-metrics.sh and cron/systemd invocations keep
working unchanged.
"""

import argparse
import json
import os
import sys
import time

PROC = "/proc"
ROOTS = [r for r in os.environ.get("AF_METRICS_ROOTS", "").split(":") if r]

STATE_NAMES = ("done", "running", "failed", "ready")

# Collector release; the exposition itself is metric contract v1 and is
# what `--version` reports (additive-only within v1, see the docs).
__version__ = "1.0.0"
CONTRACT_VERSION = 1


def build_parser():
    """CLI surface: --version/--help only; collection stays env-driven."""
    parser = argparse.ArgumentParser(
        prog="af-metrics.py",
        description=(
            "Emit agentflow campaign/worker Prometheus textfile metrics"
            " (metric contract v{}) for the campaigns RUNNING on this host."
            " Reads only daemon state (run-state.json, af.pid, receipts/);"
            " never touches the campaigns.".format(CONTRACT_VERSION)
        ),
        epilog=(
            "Collection is environment-driven (no flags needed):"
            " AF_METRICS_ROOTS is a colon-separated list of state roots to"
            " scan; AF_METRICS_OUT is the node_exporter textfile destination"
            " consumed by scripts/af-metrics.sh, the usual wrapper. The"
            " collector never emits a `host` label — the Prometheus scrape"
            " config owns it."
        ),
    )
    parser.add_argument(
        "--version",
        action="version",
        version="af-metrics {} (metric contract v{})".format(
            __version__, CONTRACT_VERSION
        ),
        help="print the collector version and metric contract, then exit",
    )
    return parser


def esc(v):
    """Prometheus label escaping: backslash, quote, newline."""
    return str(v).replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")


def alive(pid):
    try:
        os.kill(int(pid), 0)
        return True
    except (OSError, ValueError):
        return False


def proc_cmdline(pid):
    try:
        with open("{}/{}/cmdline".format(PROC, pid), "rb") as f:
            return f.read().decode(errors="replace").replace("\x00", " ")
    except OSError:
        return ""


def proc_environ(pid):
    try:
        with open("{}/{}/environ".format(PROC, pid), "rb") as f:
            raw = f.read().decode(errors="replace")
    except OSError:
        return {}
    out = {}
    for kv in raw.split("\x00"):
        if "=" in kv:
            k, _, v = kv.partition("=")
            out[k] = v
    return out


def looks_like_af_run(cmd):
    toks = [t for t in cmd.split() if t]
    if not toks:
        return False
    base = os.path.basename(toks[0])
    head = base.endswith("af") or base.startswith("af") or "/af" in cmd
    return head and "run" in toks[1:4]


def is_state_dir(path):
    return os.path.isfile(os.path.join(path, "af.pid")) and os.path.isfile(
        os.path.join(path, "run-state.json")
    )


def state_dirs_from_roots():
    """Collect state dirs under the configured roots (depth <= 2).

    Handles all three fleet layouts at once:
      <root>/state-<campaign>            (a campaign inside the root itself)
      <root>/<repo>/state-<campaign>     (campaigns inside repos under the root)
      <root>/<repo>/af-campaigns/<x>     (nested af-campaigns layout)
    Prunes to directories only; a dir qualifies when it carries both
    af.pid and run-state.json, so the name never needs to match.
    """
    def collect(full, out):
        if is_state_dir(full):
            out[os.path.realpath(full)] = True
            return
        sub = os.path.join(full, "af-campaigns")
        if os.path.isdir(sub):
            try:
                items = os.listdir(sub)
            except OSError:
                items = []
            for s in sorted(items):
                p = os.path.join(sub, s)
                if is_state_dir(p):
                    out[os.path.realpath(p)] = True

    seen = {}
    for root in ROOTS:
        if not os.path.isdir(root):
            continue
        try:
            root_items = sorted(os.listdir(root))
        except OSError:
            continue
        collect(root, seen)
        for entry in root_items:
            full = os.path.join(root, entry)
            if not os.path.isdir(full):
                continue
            collect(full, seen)
            # one more level inside a repo: state-*, .af-state-*
            try:
                sub_items = sorted(os.listdir(full))
            except OSError:
                continue
            for sub2 in sub_items:
                p = os.path.join(full, sub2)
                if is_state_dir(p):
                    seen[os.path.realpath(p)] = True
    return list(seen.keys())


def read_json(path):
    try:
        with open(path) as f:
            return json.load(f)
    except (OSError, ValueError):
        return None


def read_pid(state_dir):
    try:
        with open(os.path.join(state_dir, "af.pid")) as f:
            return f.read().strip()
    except OSError:
        return ""


def scan_receipts(state_dir):
    """Fold receipts: merged / gate-failed / other-failed + measured spend."""
    merged = gate_failed = failed = 0
    spend_micros = 0
    rd = os.path.join(state_dir, "receipts")
    try:
        names = os.listdir(rd)
    except OSError:
        return merged, gate_failed, failed, spend_micros
    for fn in names:
        if not fn.endswith(".json"):
            continue
        r = read_json(os.path.join(rd, fn))
        if not isinstance(r, dict):
            continue
        out = str(r.get("outcome", ""))
        if out == "merged":
            merged += 1
        elif out == "gate_failed":
            gate_failed += 1
        elif out and out not in ("spawned", "interrupted"):
            failed += 1
        cm = r.get("cost_micros")
        if isinstance(cm, (int, float)) and cm and cm > 0:
            spend_micros += int(cm)
    return merged, gate_failed, failed, spend_micros


def repo_of(state_dir):
    """Best-effort repo label for a state dir.

    Common layouts, in order:
      <repo>/state-<campaign>          -> repo = basename(<parent>)
      <repo>/af-campaigns/<campaign>   -> repo = basename(<parent>)
      ~/.local/state/agentflow/<repo>  -> repo = basename(state_dir)
      (the global XDG layout names the state dir after the repo)
    """
    parent = os.path.basename(os.path.dirname(os.path.normpath(state_dir)))
    grand = os.path.basename(
        os.path.dirname(os.path.dirname(os.path.normpath(state_dir)))
    )
    # Global XDG layout ~/.local/state/agentflow/<repo>: the state dir IS
    # the repo, so the dir name stands for both repo and campaign.
    if parent == "agentflow" and grand == "state":
        return os.path.basename(os.path.normpath(state_dir)) or "?"
    # A state container (<repo>/state-*, <repo>/.af-state-*, <repo>/af-campaigns/<x>):
    # the repo is the container's parent dir.
    if (
        parent.startswith("state")
        or parent.startswith(".af-state")
        or parent == "af-campaigns"
    ):
        return grand or "?"
    return parent or "?"


def render(state_dir, pid, uptime, repo=None):
    """Emit the metric lines for one state dir (repo/campaign labels)."""
    rs = read_json(os.path.join(state_dir, "run-state.json"))
    if not isinstance(rs, dict) or not rs:
        return []
    if not repo:
        repo = repo_of(state_dir)
    rl, cl = esc(repo), esc(os.path.basename(os.path.normpath(state_dir)))
    counts = {}
    workers = {}
    attempts = 0
    for tv in rs.values():
        if not isinstance(tv, dict):
            continue
        state = tv.get("state", "ready")
        counts[state] = counts.get(state, 0) + 1
        try:
            attempts += int(tv.get("attempts", 0) or 0)
        except (TypeError, ValueError):
            pass  # malformed run-state must not kill all metrics for this run
        if state == "running" and tv.get("attempt_worker"):
            w = str(tv["attempt_worker"])
            workers[w] = workers.get(w, 0) + 1
    merged, gate_failed, failed, spend_micros = scan_receipts(state_dir)
    active = 1 if pid and alive(pid) else 0
    stale = active == 0 and counts.get("running", 0) > 0
    base = 'repo="{}",campaign="{}"'.format(rl, cl)
    # Contract rule: af_campaign_active equals 1 exactly while af run is
    # alive; a STALE campaign (dead pid + running tasks) carries active 0
    # plus af_campaign_stale 1; a FINISHED campaign disappears from the
    # family entirely — it never reports 0 as a live value.
    if active == 1 or stale:
        lines = ["af_campaign_active{{{}}} {}".format(base, active)]
    else:
        lines = []
    if pid and uptime is not None:
        lines.append("af_campaign_uptime_seconds{{{}}} {}".format(base, uptime))
    for state in STATE_NAMES:
        lines.append(
            "af_campaign_tasks_total{{{},status=\"{}\"}} {}".format(
                base, state, counts.get(state, 0)
            )
        )
    lines.append("af_campaign_attempts_total{{{}}} {}".format(base, attempts))
    lines.append("af_campaign_merged_total{{{}}} {}".format(base, merged))
    lines.append("af_campaign_gate_failed_total{{{}}} {}".format(base, gate_failed))
    lines.append("af_campaign_failed_total{{{}}} {}".format(base, failed))
    lines.append(
        "af_campaign_spend_usd_total{{{}}} {:.6f}".format(
            base, spend_micros / 1e6
        )
    )
    for w, n in sorted(workers.items()):
        lines.append(
            "af_worker_active_attempts{{{},worker=\"{}\"}} {}".format(
                base, esc(w), n
            )
        )
    if stale:
        lines.append("af_campaign_stale{{{}}} 1".format(base))
    return lines


def main(argv=None):
    build_parser().parse_args(argv)
    now_ts = int(time.time())
    out = [
        "# HELP af_campaign_active 1 while the campaign's af run process is alive.",
        "# TYPE af_campaign_active gauge",
        "# HELP af_campaign_uptime_seconds seconds since the af run process started (af.pid mtime).",
        "# TYPE af_campaign_uptime_seconds gauge",
        "# HELP af_campaign_tasks_total tasks in a run-state status (done/running/failed/ready).",
        "# TYPE af_campaign_tasks_total gauge",
        "# HELP af_campaign_attempts_total attempts recorded in run-state across its tasks.",
        "# TYPE af_campaign_attempts_total gauge",
        "# HELP af_campaign_merged_total receipts with outcome merged.",
        "# TYPE af_campaign_merged_total gauge",
        "# HELP af_campaign_gate_failed_total receipts with outcome gate_failed.",
        "# TYPE af_campaign_gate_failed_total gauge",
        "# HELP af_campaign_failed_total other failed/aborted receipts (excl. merged, gate_failed).",
        "# TYPE af_campaign_failed_total gauge",
        "# HELP af_campaign_spend_usd_total measured provider-reported spend (US dollars).",
        "# TYPE af_campaign_spend_usd_total gauge",
        "# HELP af_worker_active_attempts tasks currently running on a worker.",
        "# TYPE af_worker_active_attempts gauge",
        "# HELP af_campaign_stale 1 when af.pid is dead but run-state still shows running tasks.",
        "# TYPE af_campaign_stale gauge",
    ]
    seen = set()
    # 1. live processes
    for pid in os.listdir(PROC):
        if not pid.isdigit() or not alive(pid):
            continue
        cmd = proc_cmdline(pid)
        if not looks_like_af_run(cmd):
            continue
        env = proc_environ(pid)
        repo = os.path.basename(env.get("AF_REPO_DIR", "")) or None
        sd = env.get("AF_STATE_DIR")
        if not sd:
            try:
                cwd = os.readlink("{}/{}/cwd".format(PROC, pid))
            except OSError:
                cwd = None
            if cwd:
                for cand in sorted(os.listdir(cwd)):
                    p = os.path.join(cwd, cand)
                    if is_state_dir(p):
                        sd = p
                        break
        if not sd or not os.path.isdir(sd) or os.path.realpath(sd) in seen:
            continue
        sd = os.path.realpath(sd)
        seen.add(sd)
        uptime = None
        try:
            uptime = max(0, now_ts - int(os.stat(os.path.join(sd, "af.pid")).st_mtime))
        except OSError:
            pass
        try:
            out.extend(render(sd, pid, uptime, repo))
        except Exception:  # noqa: BLE001 - one bad state dir must not kill all output
            pass
    # 2. state roots (stale/finished-but-stuck campaigns, missed processes)
    for sd in state_dirs_from_roots():
        sd = os.path.realpath(sd)
        if sd in seen:
            continue
        pid = read_pid(sd)
        if pid and alive(pid):
            continue
        rs = read_json(os.path.join(sd, "run-state.json"))
        if not isinstance(rs, dict) or not rs:
            continue
        has_running = any(
            isinstance(t, dict) and t.get("state") == "running" for t in rs.values()
        )
        if not has_running:
            continue
        uptime = None
        try:
            uptime = max(0, now_ts - int(os.stat(os.path.join(sd, "af.pid")).st_mtime))
        except OSError:
            pass
        try:
            out.extend(render(sd, pid, uptime))
        except Exception:  # noqa: BLE001 - one bad state dir must not kill all output
            pass
    sys.stdout.write("\n".join(out) + "\n")


if __name__ == "__main__":
    main()
