"""Run the public quickstart against a disposable loopback model fixture."""
import json
import os
from pathlib import Path
import subprocess
import sys
from http.server import HTTPServer
from tempfile import TemporaryDirectory
from threading import Thread
from time import monotonic

from fixtures.scripted_provider import MODEL, ScriptedRequestHandler, response

FINAL = "Release notes belong in docs/ (notes.txt)."

class Peer(ScriptedRequestHandler):
    def do_POST(self):
        try:
            assert self.path == "/v1/chat/completions"
            request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
            assert request["model"] == MODEL
            messages = request["messages"]
            if self.server.turn == 0:
                assert [t["function"]["name"] for t in request["tools"]] == ["read_file"]
                answer = {"tool_calls": [{
                    "id": "fixture-read", "type": "function", "function": {
                        "name": "read_file", "arguments": json.dumps({"path": "notes.txt"})
                    }
                }]}
            else:
                assert self.server.turn == 1
                evidence, = [m for m in messages if m.get("tool_call_id") == "fixture-read"]
                assert "Release notes belong in docs/." in evidence["content"]
                answer = {"content": FINAL}
            self.server.turn += 1
            body = json.dumps(response(answer)).encode()
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)
        except Exception as e:
            self.server.failure = e
            self.send_error(500)


with HTTPServer(("127.0.0.1", 0), Peer) as server:
    server.turn = 0
    server.failure = None
    worker = Thread(target=server.serve_forever, daemon=True)
    worker.start()
    try:
        binary = Path(sys.argv[1]).resolve(strict=True)
        env = {**os.environ, "HARNESS_BASE_URL": f"http://127.0.0.1:{server.server_port}/v1",
               "NO_PROXY": "127.0.0.1"}
        env.pop("HARNESS_API_KEY", None)
        env.pop("HARNESS_BIN", None)
        script = Path("install.sh").read_text()

        def quickstart(label, run_env):
            server.turn = 0
            server.failure = None
            start = monotonic()
            result = subprocess.run(["bash", "-s", "--", MODEL], env=run_env,
                                    input=script, capture_output=True, text=True, timeout=45)
            assert server.failure is None, server.failure
            assert result.returncode == 0, result.stderr
            assert server.turn == 2, server.turn
            assert FINAL in result.stdout, result.stdout
            print(f"Quickstart ({label}): real CLI, loopback fixture, "
                  f"read_file verified in {monotonic() - start:.2f}s")

        quickstart("PATH", {**env, "PATH": f"{binary.parent}{os.pathsep}{env['PATH']}"})
        with TemporaryDirectory(prefix="harness archive ") as archive:
            unpacked = Path(archive).resolve() / "soulsteads-harness"
            unpacked.symlink_to(binary)
            quickstart("explicit archive path", {**env, "HARNESS_BIN": str(unpacked)})
    finally:
        server.shutdown()
        worker.join()
