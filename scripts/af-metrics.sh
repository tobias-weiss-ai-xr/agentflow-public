#!/usr/bin/env bash
#
# af-metrics.sh — expose agentflow campaign state to Prometheus via the
# node_exporter textfile collector (wrapper around af-metrics.py).
#
# Emits `af_campaign_*` / `af_worker_*` metrics for the campaigns RUNNING on
# this host (plus genuinely-stuck ones, af_campaign_stale 1). Intended to run
# from root cron (~every minute) and write the node_exporter textfile so the
# central Prometheus picks it up with the `host` label from its scrape config
# (never emitted here).
#
# Env:
#   AF_METRICS_OUT      textfile destination (default
#                       /var/lib/node_exporter/textfile/af_campaigns.prom)
#   AF_METRICS_ROOTS    colon-separated roots to scan for state dirs
#                       (default $HOME/git:$HOME/.local/state/agentflow:
#                        $HOME/af-campaigns; see af-metrics.py for discovery)
#
# Collecting never fails the cron and never poisons node_exporter: a python
# failure produces an explanatory textfile line only.

set -u
SELF_DIR="$(cd "$(dirname "$0")" && pwd)"

# --version / --help pass straight through to the collector (no textfile IO):
# the metric contract version and usage text live in af-metrics.py.
case "${1:-}" in
    --version | -h | --help)
        exec /usr/bin/python3 "${AF_METRICS_PY:-$SELF_DIR/af-metrics.py}" "$@"
        ;;
esac

OUT="${AF_METRICS_OUT:-/var/lib/node_exporter/textfile/af_campaigns.prom}"
if [ ! -x "${AF_METRICS_PY:-$SELF_DIR/af-metrics.py}" ]; then
    echo "# af-metrics: af-metrics.py not found" >"${OUT}.err" 2>/dev/null
    exit 0
fi

tmp="$(mktemp "${OUT}.XXXXXX")" || exit 0
trap 'rm -f "$tmp"' EXIT

# Bound ${OUT}.err: truncate at the start of every run so repeated python
# failures can't grow it without limit (it is rm'd again on success below).
: > "${OUT}.err" 2>/dev/null || true

ROOTS="${AF_METRICS_ROOTS:-${HOME}/git:${HOME}/.local/state/agentflow:${HOME}/af-campaigns}"
AF_METRICS_ROOTS="$ROOTS" \
    /usr/bin/python3 "${AF_METRICS_PY:-$SELF_DIR/af-metrics.py}" \
        >>"$tmp" 2>>"${OUT}.err" || {
    echo "# af-metrics: python3 pass failed (see ${OUT}.err)" >>"$tmp"
}

if [ -s "$tmp" ]; then
    chmod 0644 "$tmp"
    mv "$tmp" "$OUT"
    rm -f "${OUT}.err"
fi
