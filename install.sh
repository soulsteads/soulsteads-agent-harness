#!/usr/bin/env bash
main() {
# Read-only demo for an already-installed Soulsteads Harness.
set -euo pipefail
umask 077
usage() {
  printf '%s\n' 'Usage: HARNESS_BASE_URL=http://127.0.0.1:PORT/v1 bash install.sh MODEL_ID' \
    'Requires a trusted installed soulsteads-harness and a loopback Chat Completions server with tool support.' \
    'Piped input: curl -fsSL TRUSTED_SCRIPT_URL | bash -s -- MODEL_ID' \
    'Optional: set HARNESS_API_KEY in your environment if the local server requires it.'
}
if [[ ${1:-} == --help ]]; then usage; exit 0; fi
if [[ $# != 1 || ! $1 =~ ^[-[:alnum:]_.:/@]+$ ]]; then usage >&2; exit 2; fi
if [[ ! ${HARNESS_BASE_URL:-} =~ ^http://(127\.0\.0\.1|localhost):[0-9]+/v1/?$ ]]; then
  printf '%s\n' 'Set HARNESS_BASE_URL to your existing loopback OpenAI-compatible /v1 endpoint.' >&2
  exit 2
fi
command -v soulsteads-harness >/dev/null || { printf '%s\n' 'Install soulsteads-harness from its documented source preview first.' >&2; exit 2; }
model=$1
demo=$(TMPDIR=/tmp mktemp -d)
trap 'rm -rf -- "$demo"' EXIT
mkdir "$demo/project"
printf '%s\n' 'Release notes belong in docs/.' > "$demo/project/notes.txt"
{
  printf '%s\n' '[agent]' 'id = "reader"' 'instructions = "Use read_file to inspect notes.txt. Cite the file you read."' '' '[provider]' 'base_url_env = "HARNESS_BASE_URL"'
  printf 'model = "%s"\n' "$model"
  if [[ -n ${HARNESS_API_KEY:-} ]]; then printf '%s\n' 'api_key_env = "HARNESS_API_KEY"'; fi
  printf '%s\n' '' '[grants]'
  printf 'workspace = "%s/project"\n' "$demo"
  printf '%s\n' 'tools = ["read_file"]'
} > "$demo/agent.toml"
soulsteads-harness --config "$demo/agent.toml" --home "$demo/state" \
  run --format text 'Read notes.txt and tell me where release notes belong.'
}

main "$@"
