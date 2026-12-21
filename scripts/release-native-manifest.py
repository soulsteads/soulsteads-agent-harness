#!/usr/bin/env python3
"""Create native release artifacts and validate a prepopulated GitHub Release."""
import argparse
from hashlib import file_digest, sha256
import json
from pathlib import Path
import re
import shutil
import subprocess
from urllib.parse import quote, unquote

PRODUCT = "soulsteads-harness"
PLATFORMS = {"linux-amd64": "amd64", "linux-arm64": "arm64", "macos-arm64": None, "macos-x86_64": None}
SEMVER = re.compile(r"v(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)")
GLIBC_MINIMUM = b"linux-amd64 2.39\nlinux-arm64 2.39\n"
CHECKSUM = re.compile(r"([0-9a-f]{64})  ([a-zA-Z0-9_+~.-]+)")


def payloads(tag, platform):
    version = tag[1:]
    names = [f"{PRODUCT}-{version}-{platform}.tar.gz"]
    if arch := PLATFORMS[platform]:
        names.append(f"{PRODUCT}_{version}_{arch}.deb")
    return names


def expected_names(tag, platform=None):
    if platform:
        return sorted(payloads(tag, platform))
    return sorted(["GLIBC-MINIMUM", *(name for item in PLATFORMS for name in payloads(tag, item))])


def generate_checksums(tag, directory, platform=None):
    names = expected_names(tag, platform)
    if {path.name for path in directory.iterdir()} != set(names):
        raise ValueError("Unexpected or missing staged release asset.")
    lines = []
    for name in names:
        path = directory / name
        if path.is_symlink() or not path.is_file() or path.stat().st_size == 0:
            raise ValueError(f"Expected a nonempty regular file: {name}")
        with path.open("rb") as stream:
            lines.append(f"{file_digest(stream, 'sha256').hexdigest()}  {name}\n")
    with (directory / "SHA256SUMS").open("x", encoding="ascii", newline="\n") as manifest:
        manifest.writelines(lines)


def read_manifest(data, names):
    if not data.endswith(b"\n"):
        raise ValueError("A manifest must end in a newline.")
    rows = [CHECKSUM.fullmatch(row) for row in data.decode("ascii").splitlines()]
    if not all(rows) or [row[2] for row in rows] != names:
        raise ValueError("A manifest must cover each expected payload exactly once in name order.")
    return {row[2]: row[1] for row in rows}


def collect(tag, staging, output, attempt):
    if not re.fullmatch(r"[1-9][0-9]*", attempt):
        raise ValueError("Expected a positive workflow run attempt.")
    prefixes = {f"harness-native-{attempt}-{platform}": platform for platform in PLATFORMS}
    if {entry.name for entry in staging.iterdir()} != prefixes.keys():
        raise ValueError("Expected exactly the four native platform artifacts.")
    receipts = {}
    for folder, platform in prefixes.items():
        part = staging / folder
        names = expected_names(tag, platform)
        if part.is_symlink() or not part.is_dir():
            raise ValueError("Expected a regular platform artifact directory.")
        if {entry.name for entry in part.iterdir()} != {*names, "SHA256SUMS"}:
            raise ValueError(f"Unexpected or missing files in {folder}.")
        manifest = part / "SHA256SUMS"
        if manifest.is_symlink() or not manifest.is_file():
            raise ValueError("Expected a regular checksum manifest.")
        for name, digest in read_manifest(manifest.read_bytes(), names).items():
            payload = part / name
            if payload.is_symlink() or not payload.is_file() or not payload.stat().st_size:
                raise ValueError("Expected a regular nonempty payload.")
            with payload.open("rb") as stream:
                if file_digest(stream, "sha256").hexdigest() != digest:
                    raise ValueError(f"Incorrect checksum for {name}.")
            receipts[name] = payload
    output.mkdir()
    (output / "GLIBC-MINIMUM").write_bytes(GLIBC_MINIMUM)
    for name, payload in receipts.items():
        shutil.copyfile(payload, output / name)
    generate_checksums(tag, output)


def get_json(path):
    return json.loads(subprocess.check_output(["gh", "api", path], timeout=30))


def verify_published(tag, repo, release_id, commit):
    if (not re.fullmatch(r"[1-9][0-9]*", release_id)
            or not re.fullmatch(r"[a-f0-9]{40}", commit)
            or not re.fullmatch(r"[a-zA-Z0-9_.-]+/[a-zA-Z0-9_.-]+", repo)):
        raise ValueError("Invalid release identity.")
    release = get_json(f"repos/{repo}/releases/{release_id}")
    if (str(release["id"]) != release_id or release["tag_name"] != tag
            or release["draft"] or release["prerelease"]):
        raise ValueError("The event does not identify the exact release and channel.")
    ref = f"refs/tags/{tag}"
    published = subprocess.check_output(
        ["git", "ls-remote", f"https://github.com/{repo}.git", ref, ref+"^{}"],
        text=True, timeout=25,
    )
    refs = {row.split()[1]: row.split()[0] for row in published.splitlines()}
    if refs.get(ref+"^{}", refs.get(ref)) != commit:
        raise ValueError("The published tag does not peel to the exact tested commit.")
    names = expected_names(tag)
    assets = get_json(f"repos/{repo}/releases/{release_id}/assets?per_page=100")
    if sorted(asset["name"] for asset in assets) != sorted([*names, "SHA256SUMS"]):
        raise ValueError("Expected six release payloads and SHA256SUMS.")
    named = {asset["name"]: asset for asset in assets}
    expected_url = f"https://github.com/{repo}/releases/download/{tag}/"
    for asset in named.values():
        if (asset["state"] != "uploaded" or asset["size"] <= 0
                or not re.fullmatch(r"sha256:[0-9a-f]{64}", asset.get("digest") or "")
                or unquote(asset["browser_download_url"]) != expected_url + asset["name"]):
            raise ValueError(f"Missing digest or unexpected release download URL for {asset['name']}.")
    manifest = subprocess.check_output(
        ["curl", "--fail", "--silent", "--show-error", "--location", "--proto", "=https",
         "--proto-redir", "=https", "--max-time", "25", "--max-filesize", "8192",
         f"https://github.com/{repo}/releases/download/{quote(tag, safe='')}/SHA256SUMS"], timeout=30,
    )
    if (not manifest.endswith(b"\n") or len(manifest) != named["SHA256SUMS"]["size"]
            or "sha256:"+sha256(manifest).hexdigest() != named["SHA256SUMS"]["digest"]):
        raise ValueError("The checksum manifest bytes do not match the recorded asset.")
    checksums = read_manifest(manifest, names)
    if any(named[name]["digest"] != "sha256:"+digest for name, digest in checksums.items()):
        raise ValueError("The manifest must cover each exact staged asset and match its GitHub digest.")
    if checksums["GLIBC-MINIMUM"] != sha256(GLIBC_MINIMUM).hexdigest():
        raise ValueError("The supported glibc floor changed.")
    print(f"Verified {repo} {tag} at {commit}: six packages, GLIBC-MINIMUM and SHA256SUMS.")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    sums = commands.add_parser("checksums")
    sums.add_argument("tag")
    sums.add_argument("directory", type=Path)
    sums.add_argument("--platform", choices=PLATFORMS)
    aggregate = commands.add_parser("collect")
    aggregate.add_argument("tag")
    aggregate.add_argument("staging", type=Path)
    aggregate.add_argument("output", type=Path)
    aggregate.add_argument("attempt")
    verify = commands.add_parser("verify-published")
    verify.add_argument("tag")
    verify.add_argument("repo")
    verify.add_argument("release_id")
    verify.add_argument("commit")
    args = parser.parse_args()
    if not SEMVER.fullmatch(args.tag):
        parser.error("a semantic version tag is required")
    if args.command == "checksums":
        generate_checksums(args.tag, args.directory, args.platform)
    elif args.command == "collect":
        collect(args.tag, args.staging, args.output, args.attempt)
    else:
        verify_published(args.tag, args.repo, args.release_id, args.commit)


if __name__ == "__main__":
    main()
