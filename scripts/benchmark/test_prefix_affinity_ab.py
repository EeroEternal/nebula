#!/usr/bin/env python3
"""Protocol regression tests for the prefix-affinity A/B harness."""

import importlib.util
import json
import sys
import threading
import unittest
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from unittest import mock

SCRIPTS = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SCRIPTS))

from verify_bench import run_one  # noqa: E402

spec = importlib.util.spec_from_file_location("prefix_affinity_ab", SCRIPTS / "prefix-affinity-ab.py")
prefix_ab = importlib.util.module_from_spec(spec)
spec.loader.exec_module(prefix_ab)


class CaptureHandler(BaseHTTPRequestHandler):
    body = None

    def do_POST(self):
        type(self).body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        payload = b'data: {"choices":[]}\n\ndata: [DONE]\n\n'
        self.send_response(200)
        self.send_header("Content-Type", "text/event-stream")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def log_message(self, _format, *_args):
        pass


class PrefixAffinityProtocolTest(unittest.TestCase):
    def setUp(self):
        CaptureHandler.body = None
        self.server = ThreadingHTTPServer(("127.0.0.1", 0), CaptureHandler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)
        self.thread.start()
        self.url = "http://127.0.0.1:%d/v1/chat/completions" % self.server.server_port

    def tearDown(self):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()

    def request(self, chat_completions):
        return run_one(1, self.url, "qwen", "shared prefix", 4, None, 5.0,
                       chat_completions=chat_completions)

    def test_chat_mode_uses_messages_not_legacy_prompt(self):
        result = self.request(True)
        self.assertEqual(result["status"], 200)
        self.assertEqual(
            CaptureHandler.body["messages"], [{"role": "user", "content": "shared prefix"}]
        )
        self.assertNotIn("prompt", CaptureHandler.body)

    def test_legacy_completions_payload_is_unchanged(self):
        result = self.request(False)
        self.assertEqual(result["status"], 200)
        self.assertEqual(CaptureHandler.body["prompt"], "shared prefix")
        self.assertNotIn("messages", CaptureHandler.body)

    def test_default_url_targets_xengine_chat_api(self):
        argv = [
            "prefix-affinity-ab.py",
            "--model",
            "qwen",
            "--static-strategy",
            "prefix_affinity",
        ]
        with mock.patch.object(sys, "argv", argv):
            args = prefix_ab.parse_args()
        self.assertEqual(
            args.completions_url, "http://127.0.0.1:8081/v1/chat/completions"
        )


if __name__ == "__main__":
    unittest.main()
