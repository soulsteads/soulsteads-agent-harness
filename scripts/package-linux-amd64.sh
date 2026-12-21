#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C
[[ $# == 2 || $# == 3 ]] || {
  echo 'usage: package-linux-amd64.sh RELEASE_BINARY NEW_OUTPUT_DIRECTORY [amd64|arm64]' >&2
  exit 2
}
arch=${3:-amd64}
case "$arch" in
  amd64) machine='Advanced Micro Devices X86-64'; loader='ld-linux-x86-64.so.2' ;;
  arm64) machine='AArch64'; loader='ld-linux-aarch64.so.1' ;;
  *) echo "unsupported Debian architecture: $arch" >&2; exit 2 ;;
esac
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
observed=$(sed -n 's/^[[:space:]]*Machine:[[:space:]]*//p' <<< "$header")
[[ $header =~ Class:[[:space:]]+ELF64 && $observed == "$machine" ]] || {
  echo "expected a Linux $arch ELF binary" >&2; exit 1;
}
libs=$(readelf -dW "$binary" | awk '/\(NEEDED\)/ {gsub(/[\[\]]/, "", $NF); print $NF}')
grep -Fxq libc.so.6 <<< "$libs"
if grep -Fxv -e libc.so.6 -e libm.so.6 -e libgcc_s.so.1 -e "$loader" <<< "$libs"; then
  echo 'unexpected shared library dependency' >&2; exit 1
fi
abi=$(readelf -VW "$binary")
floor=$(awk '/Name: GLIBC_[0-9]/ {sub(/^GLIBC_/, "", $3); print $3}
             /Name: GLIBC_ABI_DT_RELR/ {print "2.36"}' <<< "$abi" | sort -V | tail -n 1)
if [[ ! $floor =~ ^[0-9]+(\.[0-9]+)+$ ]] || ! dpkg --compare-versions "$floor" le 2.39; then
  echo "unsupported glibc requirement: ${floor:-unknown}" >&2
  exit 1
fi

work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
mkdir -- "$dist"
dist=$(realpath -- "$dist")
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-0}
archive="$name-$version-linux-$arch.tar.gz"
deb="${name}_${version}_${arch}.deb"
install -Dm755 "$binary" "$work/archive/$name"
install -m644 "$repo/LICENSE" "$work/archive/LICENSE"
notices=(NOTICE)
if [[ -f "$repo/THIRD-PARTY-NOTICES" ]]; then
  notices+=(THIRD-PARTY-NOTICES)
  if [[ -f "$repo/THIRD-PARTY-NOTICES.sha256" ]]; then
    notices+=(THIRD-PARTY-NOTICES.sha256)
  fi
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
Architecture: $arch
Maintainer: Soulsteads <soulsteads@gmail.com>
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
