# SPDX-License-Identifier: PolyForm-Noncommercial-1.0.0
# SPDX-FileCopyrightText: 2026 Bartosz Tomczyk <bartekplus@gmail.com>

import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import importlib.util
from pathlib import Path
import tempfile
import threading
import time
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location("vectors", Path(__file__).with_name("check-external-vectors.py"))
vectors = importlib.util.module_from_spec(spec)
spec.loader.exec_module(vectors)


class ReleaseTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.sample = self.root / "sample.ivf"
        self.data = b"complete sample"
        self.requests = []
        self.stall_tls = False
        resume = threading.Event()
        test = self

        class Handler(BaseHTTPRequestHandler):
            def handle(self):
                if test.stall_tls:
                    test.requests.append("TLS")
                    resume.wait(5)
                else:
                    super().handle()

            def do_GET(self):
                test.requests.append(self.path)
                self.send_response(200)
                self.send_header("Content-Length", str(len(test.data)))
                self.end_headers()
                if len(test.requests) <= test.stalls:
                    self.wfile.write(b"x")
                    resume.wait(5)
                else:
                    self.wfile.write(test.body)

        server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        thread = threading.Thread(target=server.serve_forever, args=(0.02,))
        thread.start()
        self.addCleanup(server.server_close)
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        self.addCleanup(resume.set)
        self.port = server.server_port
        self.enterContext(patch.object(vectors, "__file__", str(self.root / "scripts/check-external-vectors.py")))
        self.enterContext(patch.object(vectors, "DOWNLOAD_IDLE_SECONDS", 0.25))

    def fetch(self, body, stalls=0):
        self.body, self.stalls = body, stalls
        scheme = "https" if self.stall_tls else "http"
        manifest = self.root / "tests/conformance/ewouth-av2.toml"
        manifest.parent.mkdir(parents=True, exist_ok=True)
        manifest.write_text(f"""schema_version = 1
threads = [1, 7]
source = "{scheme}://127.0.0.1:{self.port}"
[[stream]]
path = "{self.sample.name}"
release = "test"
input_sha256 = "{hashlib.sha256(self.data).hexdigest()}"
""")
        vectors.check("ewouth-av2", self.root, None, fetch=[self.sample.name])

    def test_tls_handshake_timeout_retries(self):
        self.stall_tls = True
        with self.assertRaisesRegex(SystemExit, r"sample\.ivf.*download timed out"):
            self.fetch(self.data)
        self.assertEqual(self.requests, ["TLS"] * 3)
        self.assertFalse(self.sample.exists())

    def test_fetch_checks_the_given_directory_not_a_nested_one(self):
        nested = self.root / "samples"
        nested.mkdir()
        (nested / self.sample.name).write_bytes(self.data)
        self.sample.write_bytes(b"wrong")
        with self.assertRaisesRegex(SystemExit, "input SHA-256 differs"):
            self.fetch(self.data)

    def test_retry_replaces_partial_data(self):
        self.fetch(self.data, stalls=1)
        self.assertEqual(self.sample.read_bytes(), self.data)
        self.assertEqual(len(self.requests), 2)

    def test_stalled_download_and_retry(self):
        start = time.monotonic()
        with self.assertRaisesRegex(SystemExit, r"sample\.ivf.*download.*timed out"):
            self.fetch(self.data, stalls=3)
        self.assertLess(time.monotonic() - start, 3)
        self.assertFalse(self.sample.exists())
        self.assertEqual(len(self.requests), 3)
        self.fetch(self.data)
        self.assertEqual(self.sample.read_bytes(), self.data)
        self.assertEqual(self.requests, ["/releases/download/test/sample.ivf"] * 4)

    def test_incomplete_or_corrupt_download_does_not_enter_cache(self):
        for body, message in [(self.data[:1], "download failed"), (b"x" * len(self.data), "input SHA-256 differs")]:
            with self.subTest(body=body):
                with self.assertRaisesRegex(SystemExit, rf"sample\.ivf.*{message}"):
                    self.fetch(body)
                self.assertFalse(self.sample.exists())

    def test_cached_input_still_requires_the_manifest_hash(self):
        self.sample.write_bytes(b"wrong")
        with self.assertRaisesRegex(SystemExit, "input SHA-256 differs"):
            self.fetch(self.data)
        self.assertEqual(self.requests, [])
