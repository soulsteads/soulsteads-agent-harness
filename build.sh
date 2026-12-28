#!/usr/bin/env bash
set -e
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)
source "$root/vendor/soulsteads-build/build-common.sh"
platform_build_parse "$@"
if [[ "$PLATFORM_BUILD_HELP" == 1 ]]; then
    cat <<'HELP'
Usage: ./build.sh [--install-dir PATH]

Build the native Harness CLI.
Locked release build; reuse Cargo's build cache. No installation by default.
--install-dir PATH copies only soulsteads-harness to that directory.
An existing different file is not replaced. No service is started.
HELP
    exit 0
fi
cd "$root"
platform_build_cargo_binary soulsteads-harness
