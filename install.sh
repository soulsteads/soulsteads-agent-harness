#!/usr/bin/env bash
main() {
# Read-only demo for an already-installed Soulsteads Harness.
set -euo pipefail
umask 077
usage() {
  printf '%s\n' 'Usage: HARNESS_BASE_URL=http://127.0.0.1:PORT/v1 bash install.sh MODEL_ID' \
    'Runs a disposable demo; it does not install Harness or a model server.' \
    'Requires a loopback Chat Completions server with tool support.' \
    'Piped input: curl -fsSL TRUSTED_SCRIPT_URL | bash -s -- MODEL_ID' \
    'Use soulsteads-harness on PATH, or set HARNESS_BIN to the absolute path of an extracted executable.' \
    'Optional: set HARNESS_API_KEY in your environment if the local server requires it.'
}
if [[ ${1:-} == --help || ${1:-} == -h ]]; then usage; exit 0; fi
if [[ $# != 1 || ! $1 =~ ^[-[:alnum:]_.:/@]+$ ]]; then usage >&2; exit 2; fi
if [[ ! ${HARNESS_BASE_URL:-} =~ ^http://(127\.0\.0\.1|localhost):[0-9]+/v1/?$ ]]; then
  printf '%s\n' 'Set HARNESS_BASE_URL to your existing loopback OpenAI-compatible /v1 endpoint.' >&2
  exit 2
fi
if [[ ${HARNESS_BIN+x} ]]; then
  if [[ $HARNESS_BIN != /* || ! -f $HARNESS_BIN || ! -x $HARNESS_BIN ]]; then
    printf '%s\n' 'HARNESS_BIN must be the absolute path to an executable Harness file.' >&2
    exit 2
  fi
  harness=$HARNESS_BIN
else
  harness=$(command -v soulsteads-harness) || {
    printf '%s\n' 'Harness was not found on PATH. Download a native release, or build it from source.' \
      'If you already unpacked a release, set HARNESS_BIN to the absolute path to its soulsteads-harness executable.' \
      'https://github.com/soulsteads/soulsteads-agent-harness/blob/main/docs/native-releases.md' >&2
    exit 2
  }
fi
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
"$harness" --config "$demo/agent.toml" --home "$demo/state" \
  run --format text 'Read notes.txt and tell me where release notes belong.'
}

main "$@"
