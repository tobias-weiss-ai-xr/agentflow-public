#!/usr/bin/env python3
"""decide-shim — the decide worker's command for af's decision layer (ADR-18).

af declares the decide worker as an ordinary `command` worker whose template
is `python3 scripts/decide-shim.py {prompt}` (stdlib only, no dependencies).
The prompt file holds one JSON request — `{"question": str, "options":
[{"id", "text"}, … 1..5]}` — which is forwarded verbatim to a decide-server
`POST /decide` endpoint; the server's JSON response (option_ids,
probabilities, raw_probabilities, temperature, calibrated) is printed on
stdout and parsed by `agentflow::decision`.

Any failure (unreachable server, non-2xx, bad body) exits non-zero: af
journals the error, defers the decision, and the campaign continues under
its pre-existing policy (fail open). Exactly five options is the
decide-server contract; af never sends more.

Environment:
  AF_DECIDE_URL   endpoint (default http://127.0.0.1:8787/decide)
  AF_DECIDE_TOKEN optional bearer token
"""

import json
import os
import sys
import urllib.error
import urllib.request


def main(argv: list[str]) -> int:
    if len(argv) != 2:
        print(f"usage: {argv[0]} PROMPT_FILE", file=sys.stderr)
        return 2
    try:
        with open(argv[1], encoding="utf-8") as fh:
            request = json.load(fh)
        question = request["question"]
        options = request["options"]
    except (OSError, ValueError, KeyError) as exc:
        print(f"decide-shim: bad prompt file: {exc}", file=sys.stderr)
        return 3
    if not isinstance(question, str) or not isinstance(options, list) or not 1 <= len(options) <= 5:
        print("decide-shim: request needs a question and 1..5 options", file=sys.stderr)
        return 3

    url = os.environ.get("AF_DECIDE_URL", "http://127.0.0.1:8787/decide")
    body = json.dumps({"question": question, "options": options}).encode()
    req = urllib.request.Request(url, data=body, headers={"content-type": "application/json"})
    token = os.environ.get("AF_DECIDE_TOKEN")
    if token:
        req.add_header("authorization", f"Bearer {token}")
    try:
        # The caller (af) bounds the whole worker run by decisions.timeout_s;
        # no client-side timeout beyond that budget is needed here.
        with urllib.request.urlopen(req) as resp:
            answer = json.load(resp)
    except (urllib.error.URLError, ValueError) as exc:
        print(f"decide-shim: {url} failed: {exc}", file=sys.stderr)
        return 1
    print(json.dumps(answer))
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv))
