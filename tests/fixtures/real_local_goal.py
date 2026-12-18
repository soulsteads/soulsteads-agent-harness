#!/usr/bin/env python3
"""Qualify local goal recovery with a real, disposable loopback llama.cpp model."""
import argparse
import hashlib
import json
import pathlib
import subprocess
import tempfile
import threading
import urllib.parse
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

ARTIFACT = "greeting.json"
WRONG = '{"template":"Welcome!"}\n'
CORRECT = '{"template":"Welcome, {name}!"}'


def digest(value):
    return hashlib.sha256(value).hexdigest()


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("binary", type=pathlib.Path)
    p.add_argument("model_endpoint", help="e.g. http://127.0.0.1:8080/v1")
    a = p.parse_args()
    endpoint = urllib.parse.urlsplit(a.model_endpoint)
    if endpoint.scheme != "http" or endpoint.hostname != "127.0.0.1" or not endpoint.port or endpoint.path != "/v1" or endpoint.netloc != f"127.0.0.1:{endpoint.port}" or endpoint.query or endpoint.fragment:
        p.error("model endpoint must be http://127.0.0.1:PORT/v1")
    incoming = []
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    held = threading.Event()
    release = threading.Event()

    with tempfile.TemporaryDirectory() as tmp:
        root = pathlib.Path(tmp)
        ws = root / "work"
        home = root / "state"
        cfg = root / "operator.toml"
        ws.mkdir()
        artifact = ws / ARTIFACT
        artifact.write_text(WRONG, encoding="utf-8")

        class Proxy(BaseHTTPRequestHandler):
            def do_POST(self):
                assert self.path == "/v1/chat/completions", self.path
                body = self.rfile.read(int(self.headers["Content-Length"]))
                messages = json.loads(body)["messages"]
                has_receipt = any(m["role"] == "tool" for m in messages)
                if has_receipt and artifact.read_bytes() == CORRECT.encode():
                    # Reaching the next inference request is the cutpoint:
                    # the engine journals the successful tool result first.
                    incoming.append("held_after_write")
                    held.set()
                    release.wait(45)
                    return
                incoming.append("forwarded")
                req = urllib.request.Request(
                    a.model_endpoint + "/chat/completions",
                    body, {"Content-Type": "application/json"},
                )
                with opener.open(req, timeout=40) as response:
                    reply = response.read()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(reply)

            def log_message(self, *_args):
                pass

        with ThreadingHTTPServer(("127.0.0.1", 0), Proxy) as proxy:
            threading.Thread(target=proxy.serve_forever, daemon=True).start()
            cfg.write_text(f"""
[agent]
id = "local-demo"
instructions = "Use write_file to fix the originally requested file. Do not access other files."
[provider]
base_url = "http://127.0.0.1:{proxy.server_port}/v1"
model = "local"
stream = false
[grants]
workspace = {json.dumps(str(ws))}
tools = ["write_file"]
[limits]
max_turns = 6
max_tool_calls = 2
deadline_secs = 90
[goal]
artifact = "{ARTIFACT}"
sha256 = "{digest(CORRECT.encode())}"
""", encoding="utf-8")
            cmd = [a.binary.resolve(), "--config", cfg, "--home", home, "run"]
            prompt = (
                'Fix the app configuration greeting.json. Use write_file now. '
                'Use these exact write_file arguments, no trailing newline in content: '
                + json.dumps({"path": ARTIFACT, "content": CORRECT})
            )
            with (root / "first.log").open("w+") as log:
                with subprocess.Popen(cmd + [prompt], stdout=log, stderr=log,
                                      stdin=subprocess.DEVNULL) as first:
                    try:
                        if not held.wait(40):
                            log.seek(0)
                            raise AssertionError(f"no real-model write cutpoint; artifact was {artifact.read_bytes()!r}: {log.read()}")
                    finally:
                        if first.poll() is None:
                            first.kill()
                        first.wait(timeout=10)
                        release.set()
            path, = (home / "agents/local-demo/sessions").glob("*.jsonl")
            original = [json.loads(r) for r in path.read_text().splitlines()]
            assert any(r["kind"] == "tool_result" and r["status"] == "ok" for r in original)
            assert not any(r.get("disposition") == "verified" for r in original)
            count = len(incoming)
            recovered = subprocess.run(
                cmd + ["--session", path.stem, "--resume-goal"], check=True, text=True,
                stdin=subprocess.DEVNULL, capture_output=True, timeout=15,
            )
            assert "goal_verified" in recovered.stdout, recovered.stdout
            assert len(incoming) == count, incoming
            rows = [json.loads(r) for r in path.read_text().splitlines()]
            writes = [r for r in rows if r["kind"] == "tool_attempt" and r["name"] == "write_file"]
            prompts = [r for r in rows if r["kind"] == "user_message"]
            assert len(writes) == len(prompts) == 1, (len(writes), len(prompts))
            assert any(r.get("disposition") == "verified" for r in rows)
            template = json.loads(artifact.read_bytes())["template"]
            assert [template.replace("{name}", name) for name in ("Lee", "Sam")] == [
                "Welcome, Lee!", "Welcome, Sam!",
            ]
            print(json.dumps({"artifact_sha256": digest(artifact.read_bytes()),
                              "inference": incoming, "prompts": len(prompts),
                              "writes": len(writes), "goal_verified": True}, sort_keys=True))
            proxy.shutdown()


if __name__ == "__main__":
    main()
