#!/usr/bin/env python3
"""Create a normalized, checksummed native macOS CLI archive."""
from __future__ import annotations

import argparse
import gzip
import hashlib
import os
import pathlib
import re
import subprocess
import tarfile

ROOT = pathlib.Path(__file__).resolve().parents[1]
NAME = "soulsteads-harness"


def version() -> str:
    text = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
    package = re.search(r"(?ms)^\[package\]\s*$([\s\S]*?)(?=^\[|\Z)", text)
    if not package:
        raise SystemExit("could not read [package] version from Cargo.toml")
    match = re.search(r'^version\s*=\s*"([^"]+)"\s*$', package.group(1), re.M)
    if not match or not re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", match.group(1)):
        raise SystemExit("macOS package version must be stable MAJOR.MINOR.PATCH")
    return match.group(1)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("release_binary", type=pathlib.Path)
    parser.add_argument("new_output_directory", type=pathlib.Path)
    parser.add_argument("--arch", choices=("arm64", "x86_64"), default="arm64")
    args = parser.parse_args()

    source = args.release_binary
    if source.is_symlink() or not source.is_file() or not os.access(source, os.X_OK):
        raise SystemExit("release binary must be a regular executable file, not a symlink")
    source = source.resolve(strict=True)
    archs = set(subprocess.run([os.environ.get("LIPO", "/usr/bin/lipo"), "-archs", str(source)], check=True,
                               text=True, stdout=subprocess.PIPE).stdout.split())
    if archs != {args.arch}:
        raise SystemExit(f"expected an {args.arch}-only macOS binary, got {sorted(archs)}")

    dist = args.new_output_directory
    if dist.exists() or dist.is_symlink():
        raise SystemExit("output directory must not already exist")
    dist.mkdir(parents=True)
    dist = dist.resolve(strict=True)
    epoch_text = os.environ.get("SOURCE_DATE_EPOCH", "0")
    if not re.fullmatch(r"[0-9]+", epoch_text):
        raise SystemExit("SOURCE_DATE_EPOCH must be a nonnegative integer")
    epoch = int(epoch_text)
    ver = version()
    archive_name = f"{NAME}-{ver}-macos-{args.arch}.tar.gz"
    files = [(NAME, source, 0o755), ("LICENSE", ROOT / "LICENSE", 0o644), ("NOTICE", ROOT / "NOTICE", 0o644)]
    if (ROOT / "THIRD-PARTY-NOTICES").is_file():
        files.append(("THIRD-PARTY-NOTICES", ROOT / "THIRD-PARTY-NOTICES", 0o644))
        if (ROOT / "THIRD-PARTY-NOTICES.sha256").is_file():
            files.append(("THIRD-PARTY-NOTICES.sha256", ROOT / "THIRD-PARTY-NOTICES.sha256", 0o644))

    archive = dist / archive_name
    with archive.open("wb") as raw:
        with gzip.GzipFile(filename="", mode="wb", fileobj=raw, mtime=epoch, compresslevel=9) as zipped:
            with tarfile.open(fileobj=zipped, mode="w", format=tarfile.USTAR_FORMAT) as tar:
                for name, path, mode in sorted(files):
                    info = tarfile.TarInfo(name)
                    info.size = path.stat().st_size
                    info.mode = mode
                    info.uid = info.gid = 0
                    info.uname = info.gname = ""
                    info.mtime = epoch
                    with path.open("rb") as payload:
                        tar.addfile(info, payload)
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    (dist / "SHA256SUMS").write_text(f"{digest}  {archive_name}\n", encoding="ascii")
    print(f"created {archive} ({digest})")


if __name__ == "__main__":
    main()
