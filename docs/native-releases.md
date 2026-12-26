# Harness native releases

Choose either a verified native archive for your Linux or Mac architecture,
or a Debian package for supported Linux architectures. These packages
install only the Harness CLI and license material; configuration, model
access, and running the CLI remain separate. The normal-user Bash installer
is explained in [Start here](START-HERE.md#install-a-release).

Download the archive for your platform and `SHA256SUMS` from the same
[Harness v0.3.0 release](https://github.com/soulsteads/soulsteads-agent-harness/releases/tag/v0.3.0).
The table lists the v0.3.0 downloads.

| Platform | Archive | Debian package |
| --- | --- | --- |
| Linux x86-64 | `soulsteads-harness-0.3.0-linux-amd64.tar.gz` | `soulsteads-harness_0.3.0_amd64.deb` |
| Linux ARM64 | `soulsteads-harness-0.3.0-linux-arm64.tar.gz` | `soulsteads-harness_0.3.0_arm64.deb` |
| macOS Intel | `soulsteads-harness-0.3.0-macos-x86_64.tar.gz` | |
| macOS Apple Silicon | `soulsteads-harness-0.3.0-macos-arm64.tar.gz` | |

## 1. Verify the download

Verify the expected SHA-256 for your selected file before unpacking or
installing. Use `sha256sum <filename>` on Linux or `shasum -a 256 <filename>`
on macOS and compare it with the matching line in `SHA256SUMS`. Linux archives
require glibc 2.39 or newer, as recorded in `GLIBC-MINIMUM`. macOS artifacts
are qualified on the stated GitHub runner architectures and are not
Developer ID signed or notarized. macOS supports the documented native
CLI/session paths. It refuses command grants that require Linux Landlock.

## 2. Install and check the CLI

Extract the chosen archive into a private directory. Keep the license and
notice files with the binary, then run `./soulsteads-harness --version` and
`./soulsteads-harness --help`. On Linux, install a previously verified Debian
package with `sudo apt install ./soulsteads-harness_0.3.0_amd64.deb`, substituting
the ARM64 filename when appropriate. The packages install the CLI and notices.
For daily use, keep the extracted directory in a private, stable location
and add it to PATH, or use the verified Debian package as described above.
Check `soulsteads-harness --version` in your terminal, then
[configure your workspace and model](START-HERE.md#set-up-your-workspace).
Before replacing an existing CLI, stop its processes and back up its private
Home and session files.

## Maintainer handoff

1. Review the four locked dependency graphs, the tracked
   `THIRD-PARTY-NOTICES` and its fingerprint before tagging. Check that the
   version and source hashes printed inside the bundle match `Cargo.toml`
   and `Cargo.lock`, not just that the separate checksum file validates.
   Verify required third-party notice bytes against the locked dependency
   archives. If an exact notice is available only from upstream source,
   preserve the attribution and resolve the archive discrepancy before
   tagging or distributing native packages.
2. Manually dispatch `native-release.yml` on main with the exact reviewed
   main SHA. Verify the four native jobs and the aggregated artifact named
   `verified-harness-<sha>-attempt-<n>`. A retry must run all four native
   jobs in the same attempt.
3. Verify the exact six native packages, `GLIBC-MINIMUM` and `SHA256SUMS`.
   Use the full proven SHA for the immutable version tag. Select the matching
   release draft by its numeric ID. Before uploading, confirm the tag
   resolves to that SHA and that existing asset names, sizes and digests
   match the manifest. Attach only missing verified assets. Stop and inspect
   if an existing asset conflicts or an upload reports an uncertain result.
4. Re-read the exact draft and confirm every asset and checksum before
   publishing. The published-event job checks the tag and existing assets
   with read-only permissions. Check public download hashes before
   updating installer pins.

Release-related pull requests qualify Linux ARM64 and Intel macOS in this
workflow. The existing Linux amd64 and Apple Silicon workflows qualify those
platforms on the PR. The main dispatch runs the complete four-target matrix.
Linux amd64 can reuse the existing compatible cache for the pinned compiler
and target. Intel macOS and Linux ARM64 use new target keys. Apple Silicon
release qualification has its own key because the existing smoke key is tied
to its specific job and lockfile.

The v0.1.0 prerelease remains source-only. This workflow builds no packages
for a published event and performs no automatic release attachment.
