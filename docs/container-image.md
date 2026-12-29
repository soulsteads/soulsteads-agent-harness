# Run Agent Harness in a container

From the repository root, build the Linux image with Docker or Podman and
check it using disposable, network-isolated state. The smoke uses Python 3
on the host to read background task receipts. It verifies that a worker
started with `exec` records the expected loopback connection refusal, exits,
and is reaped. It checks the packaged question commands against a task with
no live question, then stops the container with `SIGTERM`.

```sh
engine=docker  # or podman
image=localhost/soulsteads-agent-harness:local
"$engine" build -t "$image" .
sh scripts/smoke-container.sh "$engine" "$image"
volume=soulsteads-agent-harness-data
"$engine" volume create "$volume"
```

The default command displays help. The image runs as UID/GID 10001 and
uses a private home under `/data`. Use a dedicated local volume. Avoid host
home directories, credentials in build contexts and engine sockets.

## Verify a read-only agent

Use a fresh volume and replace the sample endpoint and model ID with a
local tool-capable OpenAI-compatible server you operate.

```sh
"$engine" run --rm -i --network none -v "$volume:/data" --entrypoint sh "$image" -ec '
  umask 077
  set -C
  mkdir /data/state
  printf "%s\n" "fixture-42" > /data/workspace/marker.txt
  cat > /data/agent.toml
' <<'TOML'
[agent]
id = "reader"
instructions = "Read the requested workspace files."
[provider]
base_url = "http://127.0.0.1:8000/v1"
model = "your-model-id"
[grants]
workspace = "/data/workspace"
tools = ["read_file"]
TOML
"$engine" run --rm --network none -v "$volume:/data" "$image" \
  --config /data/agent.toml --home /data/state capabilities
```

Confirm that only the intended workspace and tools are available. For
an actual reply from a trusted Linux host's loopback server, use host
networking. This shares the host network namespace, including other local
services. Keep the container on a trusted machine.

```sh
"$engine" run --rm -it --network host --read-only --tmpfs /tmp -v "$volume:/data" "$image" \
  --config /data/agent.toml --home /data/state chat --tui
```

Ask the agent to read `marker.txt`. Require a read event and the exact
value `fixture-42`. Quit and inspect the same profile with `sessions`.
Keep the state and workspace together. Consult [START-HERE](START-HERE.md)
for provider credentials and additional grants. Never bake credentials
or an operator's home directory into an image.

## Run a background task

Keep a container running with Tini as PID 1 so it can reap detached
workers. This example uses the profile and volume from the read-only
setup above, with a trusted local Linux host provider. `--network host`
allows the container to reach the host's loopback server. For an offline
check, use `--network none` and point the profile at an unused
container loopback port. In that case, wait and status should report a
terminal `failed` result with `provider_error`.

```sh
container=soulsteads-harness-background
"$engine" run -d --name "$container" --network host --read-only --tmpfs /tmp \
  --cap-drop ALL --security-opt no-new-privileges -v "$volume:/data" \
  --entrypoint /usr/bin/tini "$image" -- sleep infinity

printf '%s\n' 'Read marker.txt and report its value.' |
  "$engine" exec -i "$container" soulsteads-harness \
    --config /data/agent.toml --home /data/state background start --label 'Read marker' -
```

Use the returned `id` and the same profile for each control. You can
disconnect and open another terminal while the container is up.

```sh
task_id=TASK_ID
harness() {
  "$engine" exec "$container" soulsteads-harness \
    --config /data/agent.toml --home /data/state "$@"
}
harness background list
harness background status "$task_id"
harness background wait "$task_id" --follow --seconds 90 --result
```

To stop an active task, request `harness background cancel "$task_id"`
and use `wait` or `status` to confirm its terminal outcome. See
[Background tasks](BACKGROUND.md) for review and steering commands.

### Enable operator questions for a task

Use a profile with an explicit `ask_operator` grant to let the detached
worker ask short multiple-choice questions. Keep the profile and session
home outside the granted workspace. On an existing volume, prepare a
separate `/data/questions.toml` from the reviewed provider and agent
settings and add `ask_operator` alongside only the tools the task needs.
Leave the existing profile available for its original sessions. For
example, the new profile can use this grant table.

```toml
[grants]
workspace = "/data/workspace"
tools = ["read_file", "ask_operator"]
```

Start a fresh task with that profile. If it reports `needs_input`, inspect
the question in a private terminal and submit one displayed choice number.

```sh
printf '%s\n' 'Ask whether to report the marker as a sentence or a bullet.' |
  "$engine" exec -i "$container" soulsteads-harness \
    --config /data/questions.toml --home /data/state background start --label 'Clarify format' -

task_id=TASK_ID
questions() {
  "$engine" exec "$container" soulsteads-harness \
    --config /data/questions.toml --home /data/state background "$@"
}
questions wait "$task_id" --seconds 90
questions question "$task_id"
questions answer "$task_id" REQUEST_ID 2
questions wait "$task_id" --seconds 90 --result
```

Substitute the `request` from the current question and the number you select.
The answer supplies input to that run. File permissions and any pending
tool approval still follow the profile. Use `questions cancel "$task_id"`
to cancel the task while it waits for an answer.

When finished, stop and remove the container. The volume retains the
profiles, workspace and receipts for later inspection.

```sh
"$engine" stop "$container"
"$engine" rm "$container"
```
