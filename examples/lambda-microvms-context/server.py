# Copyright (c) 2026 Erick Bourgeois, banlieue
# SPDX-License-Identifier: Apache-2.0
"""A minimal Lambda MicroVMs guest: Python standard library only.

Two listeners:

- the application on APP_PORT (8080, where the service's proxy sends
  requests): GET answers a small JSON document;
- the runtime hooks on HOOK_PORT (9000, the VMImage's microvm.port). The
  service calls each hook as a POST on that port
  (/aws/lambda-microvms/runtime/v1/<hook>); this server answers by the
  last path segment, so a bare /ready or /run works too.

Hooks:

- ready: 200 once the application listener is up (the build snapshots
  after it);
- run: 200 for any body. Makes this MicroVM's own key here, never before:
  everything made before the snapshot is shared by every MicroVM of the
  image version;
- validate, suspend, resume, terminate: 200.
"""

import hashlib
import http.server
import json
import os
import secrets
import threading
import time

APP_PORT = int(os.environ.get("APP_PORT", "8080"))
HOOK_PORT = int(os.environ.get("HOOK_PORT", "9000"))
BIND_ADDRESS = "0.0.0.0"
KEY_BYTES = 32
FINGERPRINT_HEX_CHARS = 16

APP_UP = threading.Event()
STATE_LOCK = threading.Lock()
# Filled by the run hook. Empty in the snapshot.
INSTANCE = {}


def json_reply(handler, code, body):
    data = json.dumps(body).encode()
    handler.send_response(code)
    handler.send_header("Content-Type", "application/json")
    handler.send_header("Content-Length", str(len(data)))
    handler.end_headers()
    handler.wfile.write(data)


def read_body(handler):
    length = int(handler.headers.get("Content-Length") or 0)
    return handler.rfile.read(length) if length > 0 else b""


def on_run(body):
    """Take the run hook's body, whatever it is, and make this MicroVM's key."""
    try:
        request = json.loads(body or b"{}")
    except ValueError:
        request = {}
    if not isinstance(request, dict):
        request = {}
    payload = request.get("runHookPayload")
    key = secrets.token_bytes(KEY_BYTES)
    with STATE_LOCK:
        INSTANCE.clear()
        INSTANCE.update(
            {
                "microvmId": request.get("microvmId"),
                "payloadChars": len(payload) if isinstance(payload, str) else 0,
                # The key itself never leaves the guest; its fingerprint shows
                # that two MicroVMs of one image differ.
                "keyFingerprint": hashlib.sha256(key).hexdigest()[:FINGERPRINT_HEX_CHARS],
                "runAt": time.time(),
            }
        )


class Hooks(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

    def do_POST(self):
        body = read_body(self)
        hook = self.path.split("?", 1)[0].rstrip("/").rsplit("/", 1)[-1]
        if hook == "ready" and not APP_UP.is_set():
            json_reply(self, 503, {"ready": False})
            return
        if hook == "run":
            on_run(body)
        json_reply(self, 200, {})

    do_GET = do_POST


class App(http.server.BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

    def do_GET(self):
        with STATE_LOCK:
            instance = dict(INSTANCE)
        json_reply(self, 200, {"status": "ok", "instance": instance})


def main():
    app = http.server.ThreadingHTTPServer((BIND_ADDRESS, APP_PORT), App)
    hooks = http.server.ThreadingHTTPServer((BIND_ADDRESS, HOOK_PORT), Hooks)
    threading.Thread(target=hooks.serve_forever, daemon=True).start()
    APP_UP.set()
    app.serve_forever()


if __name__ == "__main__":
    main()
