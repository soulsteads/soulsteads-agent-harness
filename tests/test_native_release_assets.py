"""Exercise the attempt-scoped Harness release handoff without network writes."""
import hashlib
import importlib.util
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
module = importlib.util.spec_from_file_location("release", ROOT / "scripts/release-native-manifest.py")
release = importlib.util.module_from_spec(module)
module.loader.exec_module(release)

TAG = "v0.3.0"
REPO = "soulsteads/soulsteads-agent-harness"
COMMIT = "a" * 40
ASSET_PREFIX = f"https://github.com/{REPO}/releases/download/{TAG}/"


class NativeReleaseTests(unittest.TestCase):
    def setUp(self):
        root = Path(self.enterContext(tempfile.TemporaryDirectory()))
        self.matrix = root / "matrix"
        self.matrix.mkdir()
        self.output = root / "release-assets"
        self.platforms = {}
        for platform in release.PLATFORMS:
            part = self.matrix / f"harness-native-2-{platform}"
            self.platforms[platform] = part
            part.mkdir()
            for name in release.expected_names(TAG, platform):
                (part / name).write_bytes(f"test payload from {platform}: {name}\n".encode())
            release.generate_checksums(TAG, part, platform)

    def collect(self, attempt="2"):
        release.collect(TAG, self.matrix, self.output, attempt)

    def test_collects_six_payloads_and_glibc_manifest(self):
        self.collect()
        names = release.expected_names(TAG)
        self.assertEqual(set(names) | {"SHA256SUMS"}, {entry.name for entry in self.output.iterdir()})
        manifest = release.read_manifest((self.output / "SHA256SUMS").read_bytes(), names)
        self.assertEqual((self.output / "GLIBC-MINIMUM").read_bytes(), release.GLIBC_MINIMUM)
        for name, sha in manifest.items():
            self.assertEqual(sha, hashlib.sha256((self.output / name).read_bytes()).hexdigest())

    def test_shared_manifest_refuses_noncanonical_rows_and_linked_new_payload(self):
        self.collect()
        manifest = (self.output / "SHA256SUMS").read_bytes()
        names = release.expected_names(TAG)
        with self.assertRaises(ValueError):
            release.read_manifest(manifest.replace(b"\n", b"\r\n"), names)
        with tempfile.TemporaryDirectory() as scratch:
            stage = Path(scratch)
            names = release.expected_names(TAG, "macos-arm64")
            outside = stage.parent / (stage.name + "-linked")
            outside.write_bytes(b"synthetic payload")
            try:
                import os
                os.link(outside, stage / names[0])
                with self.assertRaises(ValueError):
                    release.generate_checksums(TAG, stage, "macos-arm64")
                self.assertFalse((stage / "SHA256SUMS").exists())
            finally:
                outside.unlink()

    def test_missing_or_prior_attempt_artifacts_refuse(self):
        path = self.platforms["macos-arm64"]
        path.rename(path.with_name("harness-native-1-macos-arm64"))
        with self.assertRaisesRegex(ValueError, "four native"):
            self.collect()
        self.assertFalse(self.output.exists())
        with self.assertRaisesRegex(ValueError, "positive workflow"):
            self.collect("0")

    def test_payload_change_or_nonregular_asset_refuses(self):
        path = self.platforms["linux-arm64"]
        filename = release.expected_names(TAG, "linux-arm64")[0]
        asset = path / filename
        asset.write_text("mismatched package")
        with self.assertRaisesRegex(ValueError, "Incorrect checksum"):
            self.collect()
        asset.unlink()
        asset.symlink_to(path / "SHA256SUMS")
        with self.assertRaisesRegex(ValueError, "regular nonempty"):
            self.collect()
        self.assertFalse(self.output.exists())

    def test_existing_output_refuses_to_overwrite(self):
        self.output.mkdir()
        sentinel = self.output / "SHA256SUMS"
        sentinel.write_text("existing manifest")
        with self.assertRaises(FileExistsError):
            self.collect()
        self.assertEqual(sentinel.read_text(), "existing manifest")

    def published(self, *, sha=COMMIT, draft=False, prerelease=False, wrong_digest=False):
        if not self.output.exists():
            self.collect()
        names = [*release.expected_names(TAG), "SHA256SUMS"]
        manifest = (self.output / "SHA256SUMS").read_bytes()
        assets = [{
            "name": name,
            "size": (self.output / name).stat().st_size,
            "digest": "sha256:" + hashlib.sha256((self.output / name).read_bytes()).hexdigest(),
            "state": "uploaded",
            "browser_download_url": ASSET_PREFIX + name,
        } for name in names]
        if wrong_digest:
            assets[0]["digest"] = "sha256:" + "b" * 64

        def api(route):
            self.assertIn(route, (f"repos/{REPO}/releases/42", f"repos/{REPO}/releases/42/assets?per_page=100"))
            if "/assets?" in route:
                return assets
            return {"id": 42, "tag_name": TAG, "draft": draft, "prerelease": prerelease}

        def download(command, **kwargs):
            if command[0] == "git":
                return f"{'c' * 40}\trefs/tags/{TAG}\n{sha}\trefs/tags/{TAG}^{{}}\n"
            self.assertEqual(command[0], "curl")
            self.assertEqual(command[-1], ASSET_PREFIX + "SHA256SUMS")
            return manifest

        with patch.object(release, "get_json", side_effect=api), patch.object(release.subprocess, "check_output", side_effect=download):
            release.verify_published(TAG, REPO, "42", COMMIT)

    def test_read_only_published_asset_verification(self):
        self.published()
        for options, error in [
            ({"sha": "d" * 40}, "does not peel"),
            ({"draft": True}, "exact release and channel"),
            ({"prerelease": True}, "exact release and channel"),
            ({"wrong_digest": True}, "match its GitHub digest"),
        ]:
            with self.subTest(options=options), self.assertRaisesRegex(ValueError, error):
                self.published(**options)

    def test_native_release_has_only_manual_build_and_read_only_postpublication(self):
        workflow = (ROOT / ".github/workflows/native-release.yml").read_text()
        self.assertIn("permissions:\n  contents: read", workflow)
        self.assertNotIn("contents: write", workflow)
        self.assertIn("pull_request:", workflow)
        for source_input in (".gitmodules", "platform", "vendor/**"):
            self.assertIn(f"      - {source_input}\n", workflow)
        self.assertIn('fromJSON(github.event_name == ', workflow)
        self.assertNotIn("vars.HARNESS", workflow)
        self.assertNotIn("push:", workflow)
        self.assertIn("if: github.event_name == 'workflow_dispatch'", workflow)
        self.assertIn("GITHUB_REF\" == refs/heads/main", workflow)
        self.assertIn("!github.event.release.prerelease", workflow)
        legacy = (ROOT / ".github/workflows/linux-amd64.yml").read_text()
        self.assertNotIn("contents: write", legacy)
        self.assertNotIn("release_id", legacy)


if __name__ == "__main__":
    unittest.main()
