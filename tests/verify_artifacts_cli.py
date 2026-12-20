"""Check verify-artifacts output and exit codes with an installed Harness binary."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import subprocess
import tempfile


def check_installed(binary, fixture):
    workspace = fixture / "workspace"
    home = fixture / "home"
    workspace.mkdir()
    home.mkdir()
    config = fixture / "agent.toml"
    config.write_text(
        '[agent]\nid = "artifact-check"\ninstructions = "Verify the fixture."\n'
        '[provider]\nbase_url = "http://127.0.0.1:1/v1"\nmodel = "unused"\n'
        f"[grants]\nworkspace = {json.dumps(str(workspace))}\ntools = []\n"
    )
    artifact = workspace / "report.txt"
    artifact.write_bytes(b"independently checked report\n")
    manifest = fixture / "manifest.json"
    manifest.write_text(
        json.dumps({"version": 1, "files": [{
            "path": artifact.name,
            "sha256": hashlib.sha256(artifact.read_bytes()).hexdigest(),
        }]})
    )
    digest = hashlib.sha256(manifest.read_bytes()).hexdigest()

    def verify(case, path, expected_exit, pinned=digest):
        result = subprocess.run(
            [binary, "--config", config, "--home", home, "verify-artifacts",
             "--manifest", path, "--manifest-sha256", pinned,
             "--artifact-path", artifact.name],
            cwd=fixture, env={"HOME": str(home), "PATH": "/usr/bin:/bin"},
            capture_output=True, text=True, timeout=10,
        )
        assert result.returncode == expected_exit, (case, result)
        assert not result.stderr, (case, result.stderr)
        assert len(result.stdout.splitlines()) == 1, (case, result.stdout)
        output = json.loads(result.stdout)
        if expected_exit == 0:
            assert output == {"type": "artifact_verification", "matches": True,
                              "manifest_sha256": digest, "paths": [artifact.name]}, output
            assert output["matches"] is True, output
        elif expected_exit == 8:
            assert set(output) == {"type", "matches", "reason"}, output
            assert output["type"] == "artifact_verification", output
            assert output["matches"] is False, output
            assert isinstance(output["reason"], str) and output["reason"], output
        else:
            assert set(output) == {"type", "code", "message"}, output
            assert output["type"] == "error", output
            assert output["code"] == {2: "config_invalid", 3: "io_error"}[expected_exit], output
            assert isinstance(output["message"], str) and output["message"], output
        print(f"{case}: exit {result.returncode}, {output['type']}")

    verify("matching manifest and artifact", manifest, 0)
    verify("manifest digest mismatch", manifest, 8, "0" * 64)
    artifact.write_bytes(b"changed report\n")
    verify("changed artifact", manifest, 8)
    artifact.unlink()
    verify("missing artifact", manifest, 8)

    unsupported = fixture / "unsupported.json"
    unsupported.write_text('{"version":2,"files":[]}')
    verify("unsupported manifest", unsupported, 8,
           hashlib.sha256(unsupported.read_bytes()).hexdigest())
    inside = workspace / "manifest.json"
    inside.write_bytes(manifest.read_bytes())
    verify("manifest inside workspace", inside, 2)
    link = fixture / "symlink.json"
    link.symlink_to(manifest)
    verify("manifest symlink", link, 2)
    hardlink = fixture / "hardlink.json"
    os.link(manifest, hardlink)
    verify("manifest hard link", hardlink, 2)
    hardlink.unlink()
    oversized = fixture / "oversized.json"
    oversized.write_bytes(b" " * (64 * 1024 + 1))
    verify("oversized manifest", oversized, 2)
    verify("missing manifest in existing directory", fixture / "missing.json", 2)
    verify("bad digest syntax", manifest, 2, "invalid")
    verify("missing manifest parent", fixture / "missing" / "manifest.json", 3)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="harness-verify-artifacts-") as directory:
        check_installed(args.binary.resolve(strict=True), Path(directory).resolve())
