"""Drive the checkpoint comparison with the real CLI and a scripted loopback backend."""
import contextlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import subprocess
from threading import Thread
import tomllib
import unittest
from unittest.mock import patch

import real_checkpoint_continuity as pilot
from scripted_provider import response


class CheckpointProofTests(unittest.TestCase):
    def run_pilot(self, readonly=False):
        class Model(BaseHTTPRequestHandler):
            def do_POST(self):
                request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                first = request["messages"][0]["content"]
                text = ("Synthetic summary for the checkpoint fixture."
                        if first.startswith("Summarize the supplied original conversation")
                        else json.dumps(pilot.EXPECTED))
                payload = json.dumps(response({"content": text}, {"prompt_tokens": 7, "completion_tokens": 5})).encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

            def log_message(self, format, *args):
                pass

        with ThreadingHTTPServer(("127.0.0.1", 0), Model) as server:
            thread = Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                with contextlib.redirect_stdout(io.StringIO()) as output:
                    status = pilot.run(Path(os.environ["CHECKPOINT_HARNESS"]).resolve(strict=True),
                                       f"http://127.0.0.1:{server.server_port}/v1", readonly)
                return status, json.loads(output.getvalue())
            finally:
                server.shutdown()
                thread.join(timeout=4)

    def test_read_only_control_qualifies_both_recovery_arms(self):
        status, data = self.run_pilot(readonly=True)
        self.assertEqual(status, 0)
        self.assertTrue(data["read_only_recovery"])
        self.assertTrue(data["baseline"]["correct"])
        self.assertTrue(data["checkpoint"]["correct"])

    def test_prior_checkpoint_use_cannot_certify_final_recovery(self):
        real_read = Path.read_text
        real_cli = subprocess.run
        checkpoint_recovery = None

        def capture_run(*args, **kwargs):
            nonlocal checkpoint_recovery
            result = real_cli(*args, **kwargs)
            argv = args[0]
            if argv[-1] == pilot.FINAL and Path(argv[4]).name == "checkpoint":
                checkpoint_recovery = json.loads(result.stdout.splitlines()[-1])["run_id"]
            return result

        def omit_final_use(path, *args, **kwargs):
            text = real_read(path, *args, **kwargs)
            if checkpoint_recovery and path.suffix == ".jsonl":
                rows = [json.loads(line) for line in text.splitlines()]
                return "".join(json.dumps(row) + "\n" for row in rows
                               if not (row["kind"] == "compaction_used" and row["run_id"] == checkpoint_recovery))
            return text

        with patch.object(subprocess, "run", capture_run), patch.object(Path, "read_text", omit_final_use):
            with self.assertRaisesRegex(AssertionError, "no unique checkpoint selection for the final run's first request"):
                self.run_pilot()
        self.assertIsNotNone(checkpoint_recovery)

    def test_second_recovery_arm_starts_from_same_workspace_bytes(self):
        real_cli = subprocess.run
        entered_with_baseline_marker = []

        def capture_run(*args, **kwargs):
            argv = args[0]
            if argv[-1] != pilot.FINAL:
                return real_cli(*args, **kwargs)
            config = Path(argv[2])
            workspace = Path(tomllib.loads(config.read_text())["grants"]["workspace"])
            marker = workspace / "baseline-only.txt"
            entered_with_baseline_marker.append(marker.exists())
            result = real_cli(*args, **kwargs)
            if Path(argv[4]).name == "baseline":
                marker.write_text("disposable baseline-arm marker\n")
            return result

        with patch.object(subprocess, "run", capture_run):
            status, data = self.run_pilot()
        self.assertEqual(status, 1, "the observed baseline marker should fail its artifact control")
        self.assertFalse(data["baseline"]["only_expected_file"])
        self.assertEqual(entered_with_baseline_marker, [False, False])
        self.assertTrue(data["checkpoint"]["correct"])


if __name__ == "__main__":
    unittest.main()
