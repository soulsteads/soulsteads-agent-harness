#!/bin/sh
# shellcheck disable=SC2016 # Run quoted commands inside the image.
# Run the installed CLI against disposable private state with no external network.
set -eu
engine=${1:-docker}
image=${2:-localhost/soulsteads-agent-harness:smoke}
suffix=$(od -An -N 8 -tx1 /dev/urandom | tr -d " \n")
container="soulsteads-harness-smoke-$suffix"
volume=$("$engine" volume create "soulsteads-smoke-$suffix")
cleanup() {
    "$engine" rm -f "$container" >/dev/null 2>&1 || :
    "$engine" volume rm "$volume" >/dev/null
}
trap cleanup EXIT
run() {
    "$engine" run --rm --network none --read-only --tmpfs /tmp --cap-drop ALL \
        --security-opt no-new-privileges --mount "type=volume,source=$volume,target=/data" "$@"
}
run --entrypoint sh "$image" -ec '
    test "$(id -u)" = 10001 && test -w /data && test -r /usr/share/doc/soulsteads-agent-harness/NOTICE
'
run "$image" --version
run --entrypoint sh -i "$image" -ec 'umask 077; mkdir /data/state; cat > /data/agent.toml' <<'TOML'
[agent]
id = "reader"
instructions = "Answer from this workspace."
[provider]
base_url = "http://127.0.0.1:17999/v1"
model = "fixture"
connect_timeout_secs = 2
[grants]
workspace = "/data/workspace"
tools = ["read_file"]
[limits]
deadline_secs = 8
TOML
run "$image" --home /data/state --config /data/agent.toml capabilities | grep -q 'read_file'
run "$image" --home /data/state --config /data/agent.toml sessions >/dev/null

"$engine" run -d --name "$container" --network none --read-only --tmpfs /tmp --cap-drop ALL \
    --security-opt no-new-privileges --mount "type=volume,source=$volume,target=/data" \
    --env 'NO_PROXY=*' --env 'no_proxy=*' --entrypoint /usr/bin/tini "$image" -- sleep infinity >/dev/null

python3 -I - "$engine" "$container" <<'PYTHON'
import json
import subprocess
import sys
import time
import uuid

engine, container = sys.argv[1:]
exec_ = [engine, "exec"]
cli = [container, "soulsteads-harness", "--home", "/data/state", "--config", "/data/agent.toml"]
instruction = "Read the private container smoke fixture."


def command(*args, prompt=None, expect_success=True):
    attach = ["-i"] if prompt is not None else []
    result = subprocess.run([*exec_, *attach, *cli, *args], input=prompt, text=True,
                            capture_output=True, timeout=20)
    assert (result.returncode == 0) == expect_success, (args, result.stdout, result.stderr)
    return result


launch = json.loads(command("background", "start", "--label", "Offline fixture", "-",
                            prompt=instruction + "\n").stdout)
assert launch["status"] == "accepted", launch
task_id = str(uuid.UUID(launch["id"]))
receipt = json.loads(command("background", "wait", task_id, "--seconds", "12").stdout)
assert receipt["id"] == task_id and receipt["terminal"] and receipt["status"] == "failed", receipt
assert receipt["error_code"] == "provider_error", receipt
progress = receipt["progress"]
assert progress["run_id"] and progress["session_id"], progress
assert progress["model_requests"] == 1 and progress["model_responses"] == 0, progress
assert progress["tool_attempts"] == 0 and progress["tool_results"] == 0, progress

status = command("background", "status", task_id, "--review", "--result").stdout
listed = command("background", "list", "--limit", "1").stdout
assert json.loads(status) == receipt and json.loads(listed)["tasks"] == [receipt], (status, listed)
assert instruction not in status and instruction not in listed
journal = json.loads(command("show", progress["session_id"]).stdout)
run, = journal["runs"]
assert run["run_id"] == progress["run_id"] and run["engine_status"] == "failed", run
assert "ConnectionRefused" in run["reason"], run
cancel = command("background", "cancel", task_id, expect_success=False)
assert "task is no longer active" in cancel.stdout + cancel.stderr, cancel
for control, argument in [("question", "<ID>"), ("answer", "<CHOICE>")]:
    help_text = command("background", control, "--help").stdout
    assert argument in help_text, help_text
for args in [("question", task_id), ("answer", task_id, str(uuid.uuid4()), "1")]:
    result = command("background", *args, expect_success=False)
    assert "no matching live operator question" in result.stdout + result.stderr, result

# The detached worker exits after publishing the receipt. Tini must reap it.
check_children = '''
    test "$(cat /proc/1/comm)" = tini
    set -- $(cat /proc/1/task/1/children)
    test "$#" = 1 && test "$(cat "/proc/$1/comm")" = sleep
'''
for _ in range(20):
    result = subprocess.run([*exec_, container, "sh", "-ec", check_children], timeout=10)
    if result.returncode == 0:
        break
    time.sleep(0.1)
else:
    raise AssertionError("the detached background worker was not reaped")
PYTHON

"$engine" stop --time 5 "$container" >/dev/null
test "$("$engine" inspect --format '{{.State.ExitCode}}' "$container")" = 143
printf '%s\n' 'Verified detached Harness launch, offline provider refusal, receipts, worker reaping and SIGTERM shutdown.'
