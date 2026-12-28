#!/usr/bin/env bash
# Fresh trusted source checkout only. Exact canonical preflight.
PLATFORM_COMMIT=ea2e08ec4a86508fa34d7a32b639c0ee8504b59a
PLATFORM_MANIFEST_SHA256=31fabbb6a6fdf8706dd166fff7be455f5b94bb0685a5d6512a2b9ba6cd063fcd
set -euo pipefail
export GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
export GIT_TERMINAL_PROMPT=0 GIT_ALLOW_PROTOCOL=https
[[ "$PLATFORM_COMMIT" =~ ^[0-9a-f]{40}$ ]]
[[ -f .gitmodules && ! -L .gitmodules ]]
modules=$(git rev-parse HEAD:.gitmodules)
[[ "$(git ls-tree HEAD -- .gitmodules)" == "100644 blob $modules"$'\t.gitmodules' ]]
[[ "$(git ls-files --stage -- .gitmodules)" == "100644 $modules 0"$'\t.gitmodules' ]]
[[ "$(git hash-object --no-filters .gitmodules)" == "$modules" ]]
git config --no-includes --blob HEAD:.gitmodules -z --list |
  cmp -s - <(printf '%s\0' $'submodule.platform.path\nplatform' \
    $'submodule.platform.url\nhttps://github.com/soulsteads/soulsteads-platform')
[[ "$(git ls-tree HEAD -- platform)" == "160000 commit $PLATFORM_COMMIT"$'\tplatform' ]]
[[ "$(git ls-files --stage -- platform)" == "160000 $PLATFORM_COMMIT 0"$'\tplatform' ]]
# Fresh checkout: reject any pre-existing local submodule URL override.
if git config --local --get-all submodule.platform.url >/dev/null; then
  exit 1
fi
git -c submodule.recurse=false -c credential.helper= submodule update --init --checkout -- platform
python3 -B platform/tooling/component_bundle.py verify-consumer \
  --consumer . --bundle vendor/soulsteads-platform \
  --commit "$PLATFORM_COMMIT" --component python-release --component rust-sse-framing \
  --manifest-sha256 "$PLATFORM_MANIFEST_SHA256"
# The product distributes identical Apache terms once, at the root.
# The Platform source's project attribution is in the root NOTICE.
python3 -B - <<'PYLEGAL'
from pathlib import Path
source = Path("platform/LICENSE").read_bytes()
label = b"Project attribution: Soulsteads Platform\n"
if source.count(label) != 1 or source.replace(
    label, b"", 1
) != Path("LICENSE").read_bytes():
    raise SystemExit("Platform Apache license terms differ")
notice = Path("platform/NOTICE").read_bytes()
if not notice or Path("NOTICE").read_bytes().count(notice) != 1:
    raise SystemExit("Expected one exact original Platform notice")
PYLEGAL
(cd vendor && shasum -a 256 -c soulsteads-platform.sha256)

# The source-build helper is an independently pinned, offline component bundle.
printf '%s  %s\n' '63f909549c59d375affb37ab40a3cf3dc72198af565256afda91589af4079866' 'vendor/soulsteads-build.sha256' | shasum -a 256 -c -
(cd vendor && shasum -a 256 -c soulsteads-build.sha256)
