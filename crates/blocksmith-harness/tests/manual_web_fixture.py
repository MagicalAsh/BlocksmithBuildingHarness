"""Serve deterministic browser UI data without starting a model agent.

Run with ``python3 tests/manual_web_fixture.py`` after building web/renderer.
This is a manual browser fixture, not a substitute for the Rust API tests.

For movement regression checks, focus the renderer and hold each W/A/S/D key,
Shift, and Space; the camera should move in the expected direction and stop
when each key is released. Verify Shift moves down, Space moves up, and
opposite vertical keys cancel; test combined horizontal/vertical movement and
both Shift keys if available. Move focus between the viewport and its canvas
while moving to confirm it continues, then move focus outside the viewport to
confirm it stops; typing in the prompt should remain unaffected.
"""

import json
from http.server import SimpleHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlsplit

WEB = Path(__file__).resolve().parents[1] / "web"
SUMMARY = {"layer": "default", "total": 1, "retained": 1, "truncated": False, "available": True}
EVENTS = [
    {"id": 1, "kind": "tool", "message": 'place({"block":"stone","pos":[0,0,0]})'},
    {"id": 2, "kind": "result", "message": 'place: {"added":1}', "affected": SUMMARY},
    {"id": 3, "kind": "tool", "message": 'place({"block":"stone","pos":[1,0,0]})'},
    {"id": 4, "kind": "result", "message": 'place: {"added":1}', "affected": SUMMARY},
    {"id": 5, "kind": "tool", "message": 'render({"camera_pos":[0,3,8],"yaw":0,"pitch":-20})'},
    {"id": 6, "kind": "result", "message": 'render: {"camera_pos":[0,3,8],"yaw":0,"pitch":-20}'},
    {"id": 7, "kind": "tool", "message": 'validate({})'},
    {"id": 8, "kind": "result", "message": 'validate: {"ok":true,"errors":[],"warnings":[]}'},
    {"id": 9, "kind": "tool", "message": 'validate({})'},
    {"id": 10, "kind": "result", "message": 'validate: {"ok":true,"errors":[],"warnings":["barrier"]}'},
    {"id": 11, "kind": "tool", "message": 'validate({})'},
    {"id": 12, "kind": "result", "message": 'validate: {"ok":false,"errors":["invalid"],"warnings":[]}'},
    {"id": 13, "kind": "tool", "message": 'undo({})'},
    {"id": 14, "kind": "result", "message": 'undo: {}'},
    {"id": 15, "kind": "tool", "message": 'layer_select({"name":"l1"})'},
    {"id": 16, "kind": "result", "message": 'layer_select: {}'},
    {"id": 17, "kind": "result", "message": 'line: {"added":1}', "affected": SUMMARY},
]


class Handler(SimpleHTTPRequestHandler):
    def __init__(self, *args, **kwargs):
        super().__init__(*args, directory=str(WEB), **kwargs)

    def json_response(self, value):
        body = json.dumps(value).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        path = urlsplit(self.path).path
        if path == "/api/state":
            self.json_response({"phase": "completed", "running": False, "completed": True,
                                "download_ready": True, "error": None, "feedback_question": None,
                                "revision": 1, "pack_revision": 0, "block_count": 2, "events": EVENTS})
        elif path == "/api/scene":
            self.json_response({"revision": 1, "voxels": [
                {"pos": [0, 0, 0], "block": "minecraft:stone"},
                {"pos": [1, 0, 0], "block": "minecraft:stone"}]})
        elif path in ("/api/events/2/affected", "/api/events/4/affected", "/api/events/17/affected"):
            self.json_response([{"pos": [0 if path.endswith("/2/affected") else 1, 0, 0],
                                 "composite_changed": True}])
        elif path == "/api/resource-pack":
            self.send_error(404)
        else:
            super().do_GET()


if __name__ == "__main__":
    ThreadingHTTPServer(("127.0.0.1", 18081), Handler).serve_forever()