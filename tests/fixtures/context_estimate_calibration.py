#!/usr/bin/env python3
"""Compare offline Harness estimates with a real loopback provider's token report."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
from urllib.parse import urlsplit

binary = Path(sys.argv[1]).resolve(strict=True)
endpoint = urlsplit(sys.argv[2])
assert endpoint.scheme == "http" and endpoint.hostname == "127.0.0.1"
assert endpoint.netloc == f"127.0.0.1:{endpoint.port}" and endpoint.path == "/v1"
assert not endpoint.query and not endpoint.fragment

tasks = (
    ("short", [], "Reply with exactly ACK. Do not call tools."),
    ("medium", [], "Reply only ACK. The following is synthetic context:\n"
                  + "\n".join(f"record_{i}: checkpoint restored fixture label cafe {i}" for i in range(17))),
    ("scoped-file-schema", ["read_file", "list_dir"], "Reply with exactly ACK. Do not call tools."),
)
results = []
with tempfile.TemporaryDirectory() as scratch:
    for name, tools, task in tasks:
        root = Path(scratch) / name
        ws = root / "work"
        ws.mkdir(parents=True)
        config = root / "config.toml"
        home = root / "state"
        config.write_text(f"""
[agent]
id = "context-calibration"
instructions = "Reply briefly. This fixture should not use tools."
[provider]
base_url = "{endpoint.geturl()}"
model = "local"
stream = false
max_tokens = 96
[grants]
workspace = {json.dumps(str(ws))}
tools = {json.dumps(tools)}
[limits]
deadline_secs = 90
[limits.model_context]
model = "local"
window_tokens = 12288
reserve_output_tokens = 192
""", encoding="utf-8")
        cmd = [binary, "--config", config, "--home", home]
        env = {"HOME": scratch, "PATH": os.defpath}
        def invoke(*args):
            result = subprocess.run([*cmd, *args], timeout=100, check=True,
                                    capture_output=True, text=True, env=env)
            return [json.loads(line) for line in result.stdout.splitlines()]
        preview, = invoke("context", "preview", "--format", "json", task)
        assert not (home / "agents").exists()
        events = invoke("run", task)
        model_requests = [r for r in events if r["type"] == "model_request"]
        response, = (r for r in events if r["type"] == "model_response")
        assert len(model_requests) == 1
        assert not any(r["type"] == "tool_attempt" for r in events)
        assert events[-1]["status"] == "completed", events[-1]
        estimate = preview["model_window"]
        actual = response["prompt_tokens"]
        results.append({"case": name, "estimated": estimate["estimated_input_tokens"],
                        "actual": actual, "schema_estimated": estimate["estimated_schema_tokens"],
                        "within_reserve": actual <= estimate["input_budget_tokens"],
                        "conservative_for_sample": actual <= estimate["estimated_input_tokens"]})
print(json.dumps(results, sort_keys=True))
