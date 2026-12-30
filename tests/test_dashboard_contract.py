"""Offline contract test: the Grafana dashboard uses only v1 af families.

monitoring/grafana/agentflow-campaigns.json is the shipped dashboard for
the af metric contract v1 (docs/campaign-monitoring-prometheus.md). Every
PromQL expression it contains — panel targets and templating queries —
must start with (and only reference) the ten documented af_campaign_ /
af_worker_ families, so a dashboard edit can never silently drift to an
undocumented metric. If the contract grows into v2, the dashboard and
V1_FAMILIES change together, deliberately.

Stdlib + pytest only, no network.
"""

import json
import re
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
DASHBOARD = REPO_ROOT / "monitoring" / "grafana" / "agentflow-campaigns.json"

# The ten families of metric contract v1 — keep in sync with
# tests/test_af_metrics.py and docs/campaign-monitoring-prometheus.md.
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

FAMILY_RE = re.compile(r"\baf_[A-Za-z0-9_:]+")
FAMILY_HEAD_RE = re.compile(r"^af_[A-Za-z0-9_:]+")
# leading PromQL function / aggregation wrappers: `count(`, `sum by (...) (`,
# `label_values(` ...
LEADING_WRAPPER_RE = re.compile(
    r"^[A-Za-z_][A-Za-z0-9_]*(?:\s+(?:by|without)\s*\([^)]*\))?\s*\(\s*"
)


def load_dashboard():
    assert DASHBOARD.is_file(), "dashboard missing: %s" % DASHBOARD
    with DASHBOARD.open() as f:
        return json.load(f)


def all_exprs(dash):
    """Every PromQL string in the dashboard: (where, expr), in order."""
    out = []

    def walk(node):
        if isinstance(node, dict):
            for key, value in node.items():
                if key == "expr" and isinstance(value, str) and value:
                    out.append(("panel target", value))
                else:
                    walk(value)
        elif isinstance(node, list):
            for item in node:
                walk(item)

    walk(dash)  # panels, rows, nested panels — wherever an `expr` hides

    for var in dash.get("templating", {}).get("list", []):
        name = var.get("name", "?")
        query = var.get("query")
        if isinstance(query, dict):
            query = query.get("query")
        if isinstance(query, str) and query:
            out.append(("templating %s" % name, query))
        definition = var.get("definition")
        if isinstance(definition, str) and definition:
            out.append(("templating %s definition" % name, definition))
    return out


def unwrap(expr):
    """Strip leading function/aggregate wrappers: `count(x)` -> `x`."""
    e = expr.strip()
    while True:
        m = LEADING_WRAPPER_RE.match(e)
        if not m:
            return e
        e = e[m.end():].strip()
        while e.endswith(")"):
            e = e[:-1].rstrip()


def test_dashboard_has_queries_to_pin():
    exprs = all_exprs(load_dashboard())
    assert exprs, "dashboard carries no PromQL expressions to pin"
    assert len(exprs) >= 10, (
        "dashboard lost panels? only %d exprs found" % len(exprs)
    )


# spec: observability/the-collector-emits-no-host-label#dashboard-selects-hosts-via-the-active-family
# spec: observability/contract-v1-has-a-public-phase-a-repo-layout#dashboard-contract-test-gates-the-dashboard
# spec: observability/the-contract-is-versioned-and-additive-only#additive-change-keeps-v1-valid
def test_every_expr_references_only_v1_families():
    for where, expr in all_exprs(load_dashboard()):
        families = FAMILY_RE.findall(expr)
        assert families, "%s: no af_ family referenced in %r" % (where, expr)
        unknown = [f for f in families if f not in V1_FAMILIES]
        assert not unknown, (
            "%s: expr drifts from metric contract v1 — %r is not one of the "
            "ten documented families: %r" % (where, unknown, expr)
        )


def test_every_expr_starts_with_a_v1_family():
    for where, expr in all_exprs(load_dashboard()):
        inner = unwrap(expr)
        m = FAMILY_HEAD_RE.match(inner)
        assert m, "%s: expr does not start with an af_ family: %r" % (
            where,
            expr,
        )
        assert m.group(0) in V1_FAMILIES, (
            "%s: expr starts with undocumented family %r: %r"
            % (where, m.group(0), expr)
        )


# spec: observability/the-collector-emits-no-host-label#the-scrape-config-adds-host-per-job
def test_templating_host_variable_reads_the_documented_family():
    """The host variable fills from the scraped af_campaign_active series."""
    dash = load_dashboard()
    variables = {
        var.get("name"): var for var in dash.get("templating", {}).get("list", [])
    }
    host = variables.get("host")
    assert host is not None, "dashboard lost its host template variable"
    query = host.get("query")
    if isinstance(query, dict):
        query = query.get("query")
    assert query == "label_values(af_campaign_active, host)", query
