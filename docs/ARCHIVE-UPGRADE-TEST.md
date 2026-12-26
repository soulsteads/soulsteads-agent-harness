# Check session continuity between Linux archives

**Use this for a developer upgrade check.** It compares two exact Linux
native archive builds in disposable state. The acceptance test is continuity
of the journal and the original artifact, not simply that the newer binary
launches. For downloading published packages, use the [native release
guide](native-releases.md) instead.

Use the Linux package script from each source checkout to build separate archives
with their accompanying `SHA256SUMS`. These can be local artifacts; this check
does not require published releases, an upstream model, or a system install.

## Run the fixture

Run from the candidate checkout:

```bash
python3 -B tests/fixtures/archive_session_upgrade.py \
  /path/to/previous/dist/soulsteads-harness-0.1.0-linux-amd64.tar.gz \
  /path/to/candidate/dist/soulsteads-harness-0.1.0-linux-amd64.tar.gz
```

Use archives you built from trusted source. The fixture verifies each archive's
checksum and executable mode, then runs both extracted binaries in the same
disposable data home. The prior binary records one file write. The candidate
inspects the old journal without contacting the loopback fixture, then resumes the
same session. The original journal must remain a byte-for-byte prefix and the
file must keep its original bytes and modification time. All data is disposable.

## What a passing result means

A passing result verifies this Linux archive-and-session path only. If both
archives report the same CLI version, the binary SHA-256 values identify the
distinct builds. This is not proof of a published release upgrade, a Debian
system install, or compatibility on other platforms.
