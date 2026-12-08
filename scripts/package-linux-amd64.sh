#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C
[[ $# == 2 ]] || { echo 'usage: package-linux-amd64.sh RELEASE_BINARY NEW_OUTPUT_DIRECTORY' >&2; exit 2; }
repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
binary=$(realpath -- "$1")
dist=$2
name=soulsteads-harness
version=$(python3 - "$repo/Cargo.toml" <<'PY'
import re
import sys
import tomllib

with open(sys.argv[1], "rb") as manifest:
    version = tomllib.load(manifest)["package"]["version"]
if not re.fullmatch(r"(?:0|[1-9][0-9]*)(?:\.(?:0|[1-9][0-9]*)){2}", version):
    sys.exit("Debian packaging currently supports stable MAJOR.MINOR.PATCH only")
print(version)
PY
)

# Match the published floor and the Debian control dependency list. Refuse new
# libraries or a raised ABI requirement instead of creating a misleading .deb.
header=$(readelf -hW "$binary")
[[ $header =~ Class:[[:space:]]+ELF64 && $header =~ Machine:[[:space:]]+Advanced\ Micro\ Devices\ X86-64 ]] || {
  echo 'expected a Linux amd64 ELF binary' >&2; exit 1;
}
libs=$(readelf -dW "$binary" | awk '/\(NEEDED\)/ {gsub(/[\[\]]/, "", $NF); print $NF}')
grep -Fxq libc.so.6 <<< "$libs"
if grep -Ev '^(libc\.so\.6|libm\.so\.6|libgcc_s\.so\.1|ld-linux-x86-64\.so\.2)$' <<< "$libs"; then
  echo 'unexpected shared library dependency' >&2; exit 1
fi
floor=$(readelf -VW "$binary" | awk '/Name: GLIBC_/ {sub(/^GLIBC_/, "", $3); print $3}' | sort -V | tail -n 1)
[[ $floor =~ ^[0-9]+(\.[0-9]+)+$ ]] && dpkg --compare-versions "$floor" le 2.39 || {
  echo "unsupported glibc requirement: ${floor:-unknown}" >&2; exit 1;
}

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir -- "$dist"
dist=$(realpath -- "$dist")
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-0}
archive="$name-$version-linux-amd64.tar.gz"
deb="${name}_${version}_amd64.deb"
install -Dm755 "$binary" "$work/archive/$name"
install -m644 "$repo/LICENSE" "$work/archive/LICENSE"
notices=(NOTICE)
if [[ -f "$repo/THIRD-PARTY-NOTICES" ]]; then
  notices+=(THIRD-PARTY-NOTICES)
fi
for notice in "${notices[@]}"; do
  install -m644 "$repo/$notice" "$work/archive/$notice"
  install -Dm644 "$repo/$notice" "$work/deb/usr/share/doc/$name/$notice"
done
tar --format=ustar --sort=name --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 \
  -C "$work/archive" -cf - LICENSE "${notices[@]}" "$name" | gzip -n > "$dist/$archive"

install -Dm755 "$binary" "$work/deb/usr/bin/$name"
install -Dm644 "$repo/LICENSE" "$work/deb/usr/share/doc/$name/copyright"
install -d -m755 "$work/deb/DEBIAN"
cat > "$work/deb/DEBIAN/control" <<EOF
Package: $name
Version: $version
Section: utils
Priority: optional
Architecture: amd64
Maintainer: Soulsteads <maintainers@project.invalid>
Homepage: https://github.com/soulsteads/soulsteads-agent-harness
Bugs: https://github.com/soulsteads/soulsteads-agent-harness/issues
Depends: libc6 (>= 2.39), libgcc-s1, ca-certificates
Description: Standalone Linux agent harness
 Runs a model with explicitly granted tools in a local workspace and records
 sessions for inspection and recovery.
EOF
chmod 0644 "$work/deb/DEBIAN/control"
# Normalize the archived tree without opening up the enclosing mktemp directory.
find "$work/deb" -type d -exec chmod 0755 {} +
dpkg-deb --root-owner-group --build "$work/deb" "$dist/$deb"
(cd -- "$dist" && sha256sum -- "$archive" "$deb" > SHA256SUMS)
