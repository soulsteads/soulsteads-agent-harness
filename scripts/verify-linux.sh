#!/usr/bin/env bash
# Verify an extracted source tree with cached registry dependencies and loopback only.
set -euo pipefail
umask 077

if [[ $# != 2 ]]; then
    printf 'Usage: %s CARGO_CACHE_HOME NEW_OUTPUT_DIRECTORY\n' "$0" >&2
    exit 2
fi
if [[ $(uname -sm) != "Linux x86_64" || $(id -u) == 0 ]]; then
    printf 'This verifier requires an unprivileged Linux x86-64 user.\n' >&2
    exit 2
fi
for tool in cargo rustc rustfmt cc python3 openssl unshare setpriv ip timeout; do
    if ! command -v "$tool" >/dev/null; then
        printf 'Missing prerequisite: %s\n' "$tool" >&2
        exit 2
    fi
done

source_dir=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
cache=$(realpath -e -- "$1")
if [[ ! -d "$cache/registry/cache" || ! -d "$cache/registry/index" ]]; then
    printf 'Cargo registry cache is missing. Populate it with cargo fetch --locked first.\n' >&2
    exit 2
fi
output=$(realpath -m -- "$2")
case "$output/" in
    "$source_dir/"*)
        printf 'Choose a new output directory outside the source tree.\n' >&2
        exit 2
        ;;
esac
# Cargo also loads configuration from the current directory and ancestors.
# Fixture-internal Cargo calls may start in either the source or output tree.
reject_cargo_config() {
    local dir=$1 config
    while true; do
        for config in "${dir%/}/.cargo/config" "${dir%/}/.cargo/config.toml"; do
            if [[ -e "$config" || -L "$config" ]]; then
                printf 'Inherited Cargo configuration is unsupported: %s\n' "$config" >&2
                exit 2
            fi
        done
        [[ "$dir" != / ]] || break
        dir=$(dirname -- "$dir")
    done
}
reject_cargo_config "$source_dir"
reject_cargo_config "$output"
mkdir -- "$output"
mkdir -- "$output/home" "$output/cargo" "$output/cargo/registry" "$output/tmp"
# Copy dependency inputs only. Cargo unpacks fresh sources and uses Cargo.lock.
cp -a -- "$cache/registry/cache" "$cache/registry/index" "$output/cargo/registry/"
outer_net=$(readlink /proc/self/ns/net)

checks=$(cat <<'CHECKS'
src=$1
out=$2
python3 - "$out" <<'PYTHON'
import json
import sys
from pathlib import Path

out = Path(sys.argv[1])
status = dict(line.split(":", 1) for line in Path("/proc/self/status").read_text().splitlines())
keys = ("CapInh", "CapPrm", "CapEff", "CapBnd", "CapAmb")
if status["NoNewPrivs"].strip() != "1" or any(int(status[key], 16) for key in keys):
    raise SystemExit("Expected no-new-privileges and empty capability sets")
identity = {key: status[key].strip() for key in (*keys, "NoNewPrivs", "Uid", "Gid")}
(out / "identity.json").write_text(json.dumps(identity, indent=2) + "\n")
links = json.loads((out / "interfaces.json").read_bytes())
if [link["ifname"] for link in links] != ["lo"] or "UP" not in links[0]["flags"]:
    raise SystemExit("Expected only an enabled loopback interface")
for filename in ("routes-v4.json", "routes-v6.json"):
    routes = json.loads((out / filename).read_bytes())
    if any(route.get("dev") != "lo" for route in routes):
        raise SystemExit(f"Unexpected route in {filename}")
PYTHON

cd -- "$src"
cargo --version
rustc --version
cargo fmt --all -- --check
cargo test --locked --offline -- --test-threads=1
cargo install --path . --locked --offline --debug --root "$out/install"
bin="$out/install/bin/soulsteads-harness"
"$bin" --version
sha256sum "$bin" > "$out/binary.sha256"
timeout -k 5s 80s python3 tests/fixtures/nh1_nh3_core_continuity.py "$bin" "$out/continuity"
timeout -k 5s 65s python3 tests/fixtures/delegated_coding_recovery.py "$bin" "$out/delegation" --cutpoint during-review
timeout -k 5s 60s python3 tests/fixtures/acp_approval_recovery.py "$bin" eof "$out/acp-eof"
timeout -k 5s 60s python3 tests/fixtures/nh4_mcp_read.py "$bin" "$out/mcp"
CHECKS
)

printf 'Running credential-free checks; evidence: %s\n' "$output"
env -i PATH="$PATH" HOME="$output/home" TMPDIR="$output/tmp" \
    CARGO_HOME="$output/cargo" CARGO_TARGET_DIR="$output/target" CARGO_BUILD_JOBS=2 \
    CARGO_NET_OFFLINE=true \
    CARGO_PROFILE_DEV_DEBUG=0 CARGO_PROFILE_TEST_DEBUG=0 CARGO_INCREMENTAL=0 \
    PYTHONDONTWRITEBYTECODE=1 LC_ALL=C.UTF-8 \
    timeout -k 10s 20m unshare -Urn bash -euo pipefail -c '
        src=$1
        out=$2
        test "$(readlink /proc/self/ns/net)" != "$3"
        ip link set lo up
        ip -j link > "$out/interfaces.json"
        ip -j route show table all > "$out/routes-v4.json"
        ip -j -6 route show table all > "$out/routes-v6.json"
        # Drop capabilities gained inside the disposable user namespace.
        exec setpriv --no-new-privs --bounding-set=-all --inh-caps=-all --ambient-caps=-all \
            bash -euo pipefail -c "$4" bash "$src" "$out"
    ' bash "$source_dir" "$output" "$outer_net" "$checks" </dev/null 2>&1 | tee "$output/verify.log"

printf 'Linux verification passed. Evidence: %s\n' "$output"
