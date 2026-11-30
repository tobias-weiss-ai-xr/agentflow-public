"""Offline tests for scripts/decide-shim.py (ADR-18).

A threading HTTP server stands in for the decide-server; no network, no
model. Covers: contract forwarding, token header, URL override, and the
fail-open exits (unreachable server, non-2xx, malformed prompt).
"""

import json
import http.server
import subprocess
import sys
import threading
import pathlib

SHIM = str(pathlib.Path(__file__).resolve().parent.parent / "scripts" / "decide-shim.py")

ANSWER = {
    "choice": 2,
    "option_ids": ["retry", "escalate_cascade", "give_up", "needs_revision"],
    "probabilities": [0.1, 0.05, 0.8, 0.05],
    "raw_probabilities": [0.01, 0.01, 0.97, 0.01],
    "temperature": 2.44,
    "calibrated": True,
}


class Handler(http.server.BaseHTTPRequestHandler):
    status = 200
    body = json.dumps(ANSWER).encode()

    def do_POST(self):  # noqa: N802
        length = int(self.headers["content-length"])
        Handler.received = (json.loads(self.rfile.read(length)), dict(self.headers))
        self.send_response(Handler.status)
        self.send_header("content-type", "application/json")
        self.end_headers()
        self.wfile.write(Handler.body)

    def log_message(self, *args):
        pass


def run(tmp_path, prompt_obj, env=None):
    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        pf = tmp_path / "decide-1.md"
        pf.write_text(json.dumps(prompt_obj) if prompt_obj is not None else "{not json")
        import os
        e = {**os.environ, "AF_DECIDE_URL": f"http://127.0.0.1:{port}/decide"}
        e.update(env or {})
        out = subprocess.run(
            [sys.executable, SHIM, str(pf)],
            capture_output=True,
            text=True,
            env=e,
        )
        return out, srv
    finally:
        srv.shutdown()


REQUEST = {
    "question": "What should the campaign do next?",
    "options": [
        {"id": "retry", "text": "run the attempt again"},
        {"id": "escalate_cascade", "text": "stronger worker"},
        {"id": "give_up", "text": "stop retrying"},
        {"id": "needs_revision", "text": "the task text is wrong"},
    ],
}


def test_forwards_the_contract_and_prints_the_answer(tmp_path):
    Handler.status, Handler.body = 200, json.dumps(ANSWER).encode()
    out, _ = run(tmp_path, REQUEST, {"AF_DECIDE_TOKEN": "sekret"})
    assert out.returncode == 0, out.stderr
    assert json.loads(out.stdout) == ANSWER
    body, headers = Handler.received
    assert body == REQUEST
    lowered = {k.lower(): v for k, v in headers.items()}
    assert lowered["authorization"] == "Bearer sekret"


def test_unreachable_server_fails_open(tmp_path):
    import os

    pf = tmp_path / "decide-1.md"
    pf.write_text(json.dumps(REQUEST))
    out = subprocess.run(
        [sys.executable, SHIM, str(pf)],
        capture_output=True,
        text=True,
        env={**os.environ, "AF_DECIDE_URL": "http://127.0.0.1:1/decide"},
    )
    assert out.returncode != 0 and out.stdout == ""


def test_non_2xx_and_bad_prompt_are_errors(tmp_path):
    Handler.status, Handler.body = 503, b"nope"
    out, _ = run(tmp_path, REQUEST)
    assert out.returncode == 1

    Handler.status, Handler.body = 200, json.dumps(ANSWER).encode()
    out, _ = run(tmp_path, None)  # unparseable prompt file
    assert out.returncode == 3

    out, _ = run(tmp_path, {"question": "q", "options": []})  # zero options
    assert out.returncode == 3
