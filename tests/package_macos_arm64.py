#!/usr/bin/env python3
"""Verify the native macOS arm64 archive and exercise its installed CLI."""
from __future__ import annotations

import hashlib
import os
import pathlib
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile


def fail(message: str) -> None:
    raise SystemExit(message)


def run(argv: list[str], *, env: dict[str, str] | None = None) -> str:
    return subprocess.run(argv, check=True, text=True, stdout=subprocess.PIPE, env=env).stdout.strip()


def main() -> None:
    if len(sys.argv) not in (3, 4) or (len(sys.argv) == 4 and sys.argv[3] != "--qualify-isolation"):
        fail("usage: package_macos_arm64.py DISTRIBUTION VERSION [--qualify-isolation]")
    qualify_isolation = len(sys.argv) == 4
    if qualify_isolation and (platform.system(), platform.machine()) != ("Darwin", "arm64"):
        fail("installed macOS isolation qualification requires native arm64 macOS")
    dist = pathlib.Path(sys.argv[1]).resolve(strict=True)
    version = sys.argv[2]
    repo = pathlib.Path(__file__).resolve().parents[1]
    package = f"soulsteads-harness-{version}-macos-arm64"
    archive_name = package + ".tar.gz"
    archive = dist / archive_name
    expected_files = {archive_name, "SHA256SUMS"}
    if set(p.name for p in dist.iterdir()) != expected_files:
        fail("distribution must contain only the archive and SHA256SUMS")
    data = archive.read_bytes()
    sums = (dist / "SHA256SUMS").read_text(encoding="ascii")
    if sums != f"{hashlib.sha256(data).hexdigest()}  {archive_name}\n":
        fail("SHA256SUMS does not match the archive")

    notices = ["NOTICE"]
    if (repo / "THIRD-PARTY-NOTICES").is_file():
        notices.append("THIRD-PARTY-NOTICES")
    expected = sorted(["LICENSE", "soulsteads-harness", *notices])
    with tarfile.open(archive, "r:gz") as bundle:
        members = bundle.getmembers()
        if sorted(m.name for m in members) != expected:
            fail(f"unexpected archive entries: {[m.name for m in members]}")
        for member in members:
            if not member.isfile() or member.uid != 0 or member.gid != 0:
                fail(f"non-normalized archive member: {member.name}")
            if member.name == "soulsteads-harness" and member.mode != 0o755:
                fail("archived CLI is not mode 0755")
            if member.name != "soulsteads-harness" and member.mode != 0o644:
                fail(f"notice file is not mode 0644: {member.name}")
        for notice in notices:
            if bundle.extractfile(notice).read() != (repo / notice).read_bytes():
                fail(f"archive notice differs from source: {notice}")
        if bundle.extractfile("LICENSE").read() != (repo / "LICENSE").read_bytes():
            fail("archive license differs from source")
        binary_bytes = bundle.extractfile("soulsteads-harness").read()

    with tempfile.TemporaryDirectory(prefix="harness-macos-arm64-smoke-") as temp:
        root = pathlib.Path(temp)
        binary = root / "soulsteads-harness"
        binary.write_bytes(binary_bytes)
        binary.chmod(0o755)
        archs = set(run([os.environ.get("LIPO", "/usr/bin/lipo"), "-archs", str(binary)]).split())
        if archs != {"arm64"}:
            fail(f"expected arm64-only Mach-O, got {sorted(archs)}")

        install = root / "install" / "bin"
        install.mkdir(parents=True)
        installed = install / "soulsteads-harness"
        home = root / "home"
        home.mkdir()
        shutil.copy2(binary, installed)
        config = root / "agent.toml"
        workspace = root / "workspace"
        workspace.mkdir()
        config.write_text(
            '[agent]\nid = "package-smoke"\ninstructions = "No model call is part of this smoke test."\n'
            '[provider]\nbase_url = "http://127.0.0.1:1/v1"\nmodel = "unused"\n'
            f'[grants]\nworkspace = "{workspace}"\ntools = []\n',
            encoding="utf-8",
        )
        env = {"PATH": f"{install}:/usr/bin:/bin", "HOME": str(home), "LC_ALL": "C"}
        if run(["soulsteads-harness", "--version"], env=env) != f"soulsteads-harness {version}":
            fail("installed CLI returned an unexpected version")
        listed = run(["soulsteads-harness", "--config", str(config), "--home", str(root / "state"), "sessions"], env=env)
        if listed != '{"agent_id":"package-smoke","sessions":[]}':
            fail(f"installed sessions smoke returned unexpected output: {listed}")
        if not home.is_dir() or any(home.iterdir()):
            fail("no-effect installed CLI smoke unexpectedly wrote to HOME")
        state = root / "state"
        if state.exists() and any(state.rglob("*")):
            fail("read-only installed sessions smoke unexpectedly wrote state")
        if qualify_isolation:
            fixture = repo / "tests" / "fixtures" / "command_isolation.py"
            subprocess.run([sys.executable, "-B", str(fixture), str(installed)], env=env, check=True)

    print(f"verified {archive_name}: checksum, normalized payload, arm64 installed CLI --version and sessions")


if __name__ == "__main__":
    main()
