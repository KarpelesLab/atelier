"""Serve CI's local release and one scripted model turn to the composite action."""

import json
import sys
from functools import partial
from http.server import HTTPServer, SimpleHTTPRequestHandler


class FixtureServer(HTTPServer):
    timeout = 120
    finished = False

    def handle_timeout(self):
        # Stop even when the install or run step never reaches the model.
        self.finished = True


class Fixture(SimpleHTTPRequestHandler):
    def do_POST(self):
        if self.path != "/v1/chat/completions":
            self.send_error(404)
            return
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if body.get("model") != "smoke-test" or not body.get("stream"):
            self.send_error(400, "Expected the configured streaming model")
            return
        if not any(
            m["role"] == "user" and "Check the local action fixture" in m["content"]
            for m in body["messages"]
        ):
            self.send_error(400, "Missing prompt input")
            return

        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.end_headers()
        for text in ("Local answer\n", "Second line"):
            chunk = {"choices": [{"index": 0, "delta": {"content": text}}]}
            self.wfile.write(f"data: {json.dumps(chunk)}\n\n".encode())
        self.wfile.write(b"data: [DONE]\n\n")
        self.server.finished = True


if __name__ == "__main__":
    handler = partial(Fixture, directory=sys.argv[1])
    with FixtureServer(("127.0.0.1", 0), handler) as server:
        print(f"url=http://127.0.0.1:{server.server_port}", flush=True)
        while not server.finished:
            server.handle_request()
