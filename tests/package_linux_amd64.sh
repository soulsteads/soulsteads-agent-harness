#!/usr/bin/env bash
# Verify the exact files the CI job will make available for download.
set -euo pipefail
[[ $# == 2 || $# == 3 ]] || { echo 'usage: package_linux_amd64.sh DISTRIBUTION VERSION [amd64|arm64]' >&2; exit 2; }
dist=$(realpath -- "$1")
version=$2
arch=${3:-amd64}
[[ $arch == amd64 || $arch == arm64 ]]
name=soulsteads-harness
archive="$name-$version-linux-$arch.tar.gz"
deb="${name}_${version}_${arch}.deb"
repo=$(cd -- "$(dirname -- "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf -- "$work"' EXIT
cd -- "$dist"
printf '%s\n' SHA256SUMS "$archive" "$deb" | sort > "$work/want"
find . -mindepth 1 -maxdepth 1 -printf '%f\n' | sort | diff - "$work/want"
awk '{print $2}' SHA256SUMS | sort | diff - <(printf '%s\n' "$archive" "$deb" | sort)
sha256sum --check --strict SHA256SUMS

notices=(NOTICE)
if [[ -f "$repo/THIRD-PARTY-NOTICES" ]]; then
  notices+=(THIRD-PARTY-NOTICES)
  if [[ -f "$repo/THIRD-PARTY-NOTICES.sha256" ]]; then
    notices+=(THIRD-PARTY-NOTICES.sha256)
  fi
fi
tar -tzf "$archive" | sort | diff - <(printf '%s\n' LICENSE "$name" "${notices[@]}" | sort)
mkdir "$work/tar"
tar -xzf "$archive" -C "$work/tar"
[[ $(dpkg-deb -f "$deb" Package) == "$name" ]]
[[ $(dpkg-deb -f "$deb" Version) == "$version" ]]
[[ $(dpkg-deb -f "$deb" Architecture) == "$arch" ]]
[[ $(dpkg-deb -f "$deb" Depends) == 'libc6 (>= 2.39), libgcc-s1, ca-certificates' ]]
# Check the stored metadata before extracting: extraction modes can be affected
# by the verifier's own umask, and an existing directory can mask a bad mode.
dpkg-deb --fsys-tarfile "$deb" | tar -tvf - | awk '$1 ~ /^d/ {print $1, $2, $NF}' | sort | diff - <(
  printf 'drwxr-xr-x root/root %s\n' ./ ./usr/ ./usr/bin/ ./usr/share/ ./usr/share/doc/ "./usr/share/doc/$name/" | sort
)
dpkg-deb --ctrl-tarfile "$deb" | tar -tvf - | awk '$1 ~ /^d/ {print $1, $2, $NF}' | diff - <(
  printf 'drwxr-xr-x root/root ./\n'
)
dpkg-deb --control "$deb" "$work/control"
[[ $(find "$work/control" -mindepth 1 -printf '%P\n') == control ]]
dpkg-deb --extract "$deb" "$work/deb"
find "$work/deb" ! -type d -printf '%P\n' | sort | diff - <(
  printf '%s\n' "usr/bin/$name" "usr/share/doc/$name/copyright" "${notices[@]/#/usr/share/doc/$name/}" | sort
)
for notice in "${notices[@]}"; do
  cmp "$work/tar/$notice" "$repo/$notice"
  cmp "$work/deb/usr/share/doc/$name/$notice" "$repo/$notice"
done
cmp "$work/tar/$name" "$work/deb/usr/bin/$name"
cmp "$work/tar/LICENSE" "$repo/LICENSE"
cmp "$work/deb/usr/share/doc/$name/copyright" "$repo/LICENSE"
mkdir "$work/home"
cd "$work"
for binary in "$work/tar/$name" "$work/deb/usr/bin/$name"; do
  [[ -f $binary && ! -L $binary && -x $binary ]]
  [[ $(env -i PATH=/usr/bin:/bin HOME="$work/home" "$binary" --version) == "$name $version" ]]
done
