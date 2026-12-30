#!/usr/bin/env bash
#
# af-metrics-push.sh — push the host's af_* textfile exposition to a
# Prometheus pushgateway (metrics/job/af-agent/instance/<host>). For hosts
# that cannot be scraped directly — no fixed IP (DHCP laptop at home and at
# campus, dual-location setups) — the collector's textfile is PUSHED over
# whatever network reaches the pushgateway, and the central Prometheus
# scrapes its LOCAL pushgateway instead of the host.
#
# Companion to scripts/af-metrics.sh/af-metrics.py. The body pushed is the
# textfile byte-for-byte, so metric contract v1 is untouched by the
# transport. Pushgateway replaces the job/instance group on each push, so
# repeats are idempotent.
#
# Never fails the cron: any failure (VPN down, pushgateway unreachable, cred
# missing) is dropped on stderr to "${OUT}.push.err" with exit 0, exactly
# like the collector's own failure policy. The side-file is truncated at the
# start of every run, so prolonged outages cannot grow it without limit.
#
# Env:
#   AF_METRICS_OUT        textfile to push (default
#                         /var/lib/node_exporter/textfile/af_campaigns.prom)
#   AF_METRICS_PUSH_URL   pushgateway URL, full path incl. job/instance
#                         labels, e.g.
#                         http://<host>:9091/metrics/job/af-agent/instance/<host>
#   AF_METRICS_PUSH_CRED  path to a 'user:password' file (default
#                         /root/.af-push-http.txt)

set -u

OUT="${AF_METRICS_OUT:-/var/lib/node_exporter/textfile/af_campaigns.prom}"
URL="${AF_METRICS_PUSH_URL:-}"
CRED="${AF_METRICS_PUSH_CRED:-/root/.af-push-http.txt}"

# Not configured -> nothing to do (local textfile collection continues).
[ -n "$URL" ] || exit 0
[ -s "$OUT" ] || exit 0
[ -r "$CRED" ] || exit 0

# Bound "${OUT}.push.err": truncate at the START of every run so at most one
# failure line persists (previously it appended forever -> unbounded growth
# while the push destination was unreachable for days).
: > "${OUT}.push.err" 2>/dev/null || true

# af-metrics.sh writes the textfile atomically (tmp+mv), so a concurrent
# read always sees a complete exposition.
curl -sS --max-time 15 --fail-with-body \
    -u "$(cat "$CRED")" \
    --data-binary @"$OUT" \
    "$URL" >/dev/null 2>>"${OUT}.push.err" || true

exit 0
