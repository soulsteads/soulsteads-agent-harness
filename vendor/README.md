# Pinned Platform source and generated components

[Platform source commit](https://github.com/soulsteads/soulsteads-platform/tree/2fee52a7b713)
(`2fee52a7b713`).

The fixed public gitlink is the reviewed source for the following generated
components. Only the ordinary generated files are consumed by product
builds and source packages.

- `python-release`: pure release build helper, not installed at runtime.
- `rust-sse-framing`: standalone SSE separator scanner, compiled as a
  private Harness module. Harness retains its mixed-line ending policy,
  total response budget, BOM handling, decoding, JSON/tool validation,
  terminal callbacks and provider/session authority.
- The settings, database, CLI, and strict JSON components implement portable terminal preferences and reviewed storage.

Platform and Harness use Apache-2.0. The product's root LICENSE contains
the identical license terms, and root NOTICE records exact upstream Platform
attribution once alongside the retained Strands attribution. The source
verifier compares the canonical terms and attribution, and the offline pins
cover both root legal files. The settings store links the bundled SQLite driver and the verified TLS PostgreSQL driver.

For a **fresh trusted Git checkout only**, check the exact reviewed
declaration and gitlink before initializing only the Platform submodule.
The canonical verifier is offline after that explicit HTTPS checkout.

```bash
bash scripts/verify-platform.sh
```

The manifest SHA-256 and commit in that script are independently recorded
product pins. The verifier checks committed HEAD, index and actual bundle
bytes, and verifies upstream legal terms and attribution. Use a fresh
trusted checkout for that source gate; do not bypass it on an unreviewed PR.

**Standalone source archives** deliberately do not contain the submodule
checkout and do not need Git or network access. Verify the committed
generated files with their independent checksum pin:

```bash
(cd vendor && shasum -a 256 -c soulsteads-platform.sha256)
```

When updating the source pin, regenerate the same selected component set
with the canonical exporter from that exact public revision, verify the
new independently reviewed manifest, update the gitlink and pin together
and retain the canonical Apache terms and Platform attribution once at the root. Do not edit vendored components by
hand. Product-specific native builds, release/provenance, runtime and
integration checks remain mandatory. Harness compiles the selected snapshots
directly and never downloads Platform at runtime.

## Developer build helper

The `soulsteads-build/` snapshot uses a separate reviewed Platform component
pin, `cc6410ff3541`. It contains only the shared
Bash build contract, Python artifact installer and component manifest. The
existing runtime Platform Gitlink and bundle remain unchanged. The source
verifier checks the fixed companion checksum and all three snapshot files.
The root `build.sh` works from the tracked source archive without fetching
Platform or initializing a submodule. Cargo may fetch its locked dependencies.
