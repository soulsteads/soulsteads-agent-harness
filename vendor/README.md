# Pinned Platform source and generated components

[Platform source commit](https://github.com/soulsteads/soulsteads-platform/tree/ea2e08ec4a86508fa34d7a32b639c0ee8504b59a)
(`ea2e08ec4a86508fa34d7a32b639c0ee8504b59a`).

The fixed public gitlink is the reviewed source for the following generated
components. Only the ordinary generated files are consumed by product
builds and source packages.

- `python-release`: pure release build helper, not installed at runtime.
- `rust-sse-framing`: standalone SSE separator scanner, compiled as a
  private Harness module. Harness retains its mixed-line ending policy,
  total response budget, BOM handling, decoding, JSON/tool validation,
  terminal callbacks and provider/session authority.
Platform is Apache-2.0; exact upstream LICENSE and NOTICE are retained
beside the generated bundle. The Cargo dependency graph is unchanged.

For a **fresh trusted Git checkout only**, check the exact reviewed
declaration and gitlink before initializing only the Platform submodule.
The canonical verifier is offline after that explicit HTTPS checkout.

```bash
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
(cd vendor && shasum -a 256 -c soulsteads-platform.sha256)
```

The manifest SHA-256 and commit above are independently recorded product
pins. Already-initialized trusted checkouts may run the final
`verify-consumer` and checksum commands without the fresh-only preflight.
The verifier checks committed HEAD, index and actual bundle bytes; do not
bypass that source checkout gate on an unreviewed PR.

**Standalone source archives** deliberately do not contain the submodule
checkout and do not need Git or network access. Verify the committed
generated files with their independent checksum pin:

```bash
(cd vendor && shasum -a 256 -c soulsteads-platform.sha256)
```

When updating the source pin, regenerate the same selected component set
with the canonical exporter from that exact public revision, verify the
new independently reviewed manifest, update the gitlink and pin together
and retain upstream license/notice. Do not edit vendored components by
hand. Product-specific native builds, release/provenance, runtime and
integration checks remain mandatory. No dependency or registry release
is added and no product runtime downloads Platform.
