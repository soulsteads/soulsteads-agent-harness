#!/usr/bin/env bash
# Install this repository's pinned release package, without configuring a service.
{
set -euo pipefail

die() { printf 'install-release.sh: %s\n' "$*" >&2; exit 1; }

dry_run=0
case $#:${1:-} in
  0:) ;;
  1:--dry-run) dry_run=1 ;;
  1:--help|1:-h)
    printf '%s\n' 'Usage: bash install-release.sh [--dry-run]' \
      'Install the published CLI only. Does not configure or start the product.'
    exit 0
    ;;
  *) die 'Unknown arguments. See --help.' ;;
esac

os=$(uname -s) || die 'Could not detect the operating system.'
arch=$(uname -m) || die 'Could not detect the CPU architecture.'
case "$os:$arch" in
  Linux:x86_64) host=linux-x86_64;;
  Linux:aarch64|Linux:arm64) host=linux-aarch64;;
  Darwin:arm64) host=macos-arm64;;
  Darwin:x86_64) host=macos-x86_64;;
  *) host=unknown;;
esac
case $host in
  linux-x86_64)
    asset=soulsteads-harness-0.3.0-linux-amd64.tar.gz
    digest=aea0deb4513416cb966df64493e5c967e255cf2659fbc7a93290f01877214e6c
    min_glibc=2.39
    member=soulsteads-harness
    ;;
  linux-aarch64)
    asset=soulsteads-harness-0.3.0-linux-arm64.tar.gz
    digest=74cc87d0d18832a43b57e123b857b0f5ba45bcece649e8817ca03ab1a6958f62
    min_glibc=2.39
    member=soulsteads-harness
    ;;
  macos-x86_64)
    asset=soulsteads-harness-0.3.0-macos-x86_64.tar.gz
    digest=c8cd5172040772afcdcad9fcd0c32efaf777194e7f24682732fe2ef6cc042161
    min_glibc=-
    member=soulsteads-harness
    ;;
  macos-arm64)
    asset=soulsteads-harness-0.3.0-macos-arm64.tar.gz
    digest=0b2bbaa5d4d6625783e0fcacada211ec3bf39cbb0b617aef3c122f9d2a4cac07
    min_glibc=-
    member=soulsteads-harness
    ;;
  *) die "No prebuilt archive for $os $arch." ;;
esac
tag=v0.3.0
repo=soulsteads-agent-harness
name=soulsteads-harness
base="https://github.com/soulsteads/$repo"
url="$base/releases/download/$tag/$asset"
release="$base/releases/tag/$tag"
setup="$base/blob/$tag/docs/START-HERE.md#set-up-your-workspace"
[[ ${HOME:-} == /* ]] || die 'HOME must be an absolute path.'
bin_dir=${SOULSTEADS_BIN_DIR:-$HOME/.soulsteads/bin}
bin_dir=${bin_dir%/}
[[ $bin_dir == /* && $bin_dir != / ]] || die 'SOULSTEADS_BIN_DIR must be an absolute user-owned directory, not /.'

if [[ $dry_run == 1 ]]; then
  printf '%s %s\nArchive: %s\nSHA-256: %s\nInstall path: %s/%s\n' "$name" "$tag" "$url" "$digest" "$bin_dir" "$name"
  exit 0
fi

require() { command -v "$1" >/dev/null || die "Missing $1. Release assets: $release"; }

[[ $EUID != 0 ]] || die 'Run as your normal user, not root or sudo.'
require stat
if stat -c '%u %a %d:%i' / >/dev/null 2>&1; then
  stat_args=(-c '%u %a %d:%i')
else
  stat_args=(-f '%u %Lp %d:%i')
fi

# Trust only this user and root in the install path. No other account may
# replace a path component. This is not isolation from the installing UID.
install_directory() {
  local path=$1 action=${2:-check} rest part next parent=/ owner=0 mode metadata identity
  local error="Unsafe install directory: $path. Use an absolute user-owned path without symlink or group/world-writable components."
  if [[ $action == temp ]]; then
    error="Unsafe temporary directory: $path. Set TMPDIR to a private directory you own or use the system temporary directory."
  fi
  [[ $path == /* && $path != */ && $path != *//* && $path != *$'\n'* && $path != *$'\r'* ]] || die "$error"
  rest=${path#/}
  while [[ -n $rest ]]; do
    part=${rest%%/*}
    if [[ $rest == */* ]]; then rest=${rest#*/}; else rest=; fi
    [[ $part != . && $part != .. ]] || die "$error"
    next=${parent%/}/$part
    [[ ! -L $next ]] || die "$error"
    if [[ ! -e $next ]]; then
      [[ $owner == "$EUID" && $action != existing && $action != temp ]] || die "$error"
      if [[ $action == create ]]; then
        # Concurrent installs may have made the same directory. Check it below.
        mkdir -m 700 -- "$next" 2>/dev/null || [[ -d $next ]] || die "Cannot create install directory: $next"
      else
        parent=$next
        continue
      fi
    fi
    [[ -d $next && ! -L $next ]] || die "$error"
    metadata=$(stat "${stat_args[@]}" "$next") || die "$error"
    read -r owner mode identity <<< "$metadata"
    [[ $mode =~ ^[0-7]{1,4}$ && ( $owner == 0 || $owner == "$EUID" ) ]] || die "$error"
    # Only the download scratch parent may be a root-owned sticky directory.
    if [[ $action == temp && -z $rest && $owner == 0 ]] && (( (8#$mode & 01000) != 0 )); then return; fi
    (( (8#$mode & 0022) == 0 )) || die "$error"
    parent=$next
  done
  [[ $owner == "$EUID" ]] || die "$error"
  if [[ $action == create || $action == existing ]]; then printf '%s\n' "$identity"; fi
}

install_directory "$bin_dir"
require curl
if command -v sha256sum >/dev/null; then
  hash_command=(sha256sum)
else
  require shasum
  hash_command=(shasum -a 256)
fi

if [[ $host == linux-* ]]; then
  requirement="The selected $host binary requires glibc $min_glibc or newer. Release assets: $release"
  glibc=$(getconf GNU_LIBC_VERSION 2>/dev/null) || die "$requirement"
  [[ $glibc =~ ^glibc\ ([0-9]{1,2})\.([0-9]{1,3})(\.[0-9]+)?$ ]] || die "$requirement"
  major=${BASH_REMATCH[1]} minor=${BASH_REMATCH[2]}
  required_major=${min_glibc%.*} required_minor=${min_glibc#*.}
  (( 10#$major > 10#$required_major || (10#$major == 10#$required_major && 10#$minor >= 10#$required_minor) )) || die "$requirement"
fi
require tar

umask 077
temp_dir=${TMPDIR:-/tmp}
[[ $temp_dir == /* ]] || die 'TMPDIR must be an absolute path.'
# macOS spells its system temp paths through /var or /tmp symlinks. Resolve
# this one path and then use only the validated physical directory.
temp_dir=$(cd -P -- "$temp_dir" && pwd -P) || die 'Could not resolve TMPDIR.'
install_directory "$temp_dir" temp
work=$(mktemp -d "$temp_dir/soulsteads-install.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

printf 'Downloading %s %s…\n' "$name" "$tag" >&2
curl -q --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
  --connect-timeout 15 --max-time 300 --max-filesize 268435456 --output "$work/$asset" "$url" \
  || die "Download failed: $url"
actual=$("${hash_command[@]}" < "$work/$asset")
[[ ${actual%% *} == "$digest" ]] || die "SHA-256 mismatch for $asset; nothing installed."

# Stage in the destination directory's filesystem, then publish with a hard
# link to the directory, not to a replaceable destination pathname.
publish_file() (
  source=$1 directory=$2 mode=$3
  name=${source##*/}
  destination=$directory/$name
  identity=$(install_directory "$directory" create)
  cd -P -- "$directory"
  [[ $(stat "${stat_args[@]}" .) == *" $identity" ]] || die "Install directory changed: $directory"
  stage=$(mktemp -d ./.soulsteads-install.XXXXXXXX)
  trap 'rm -rf -- "$stage"' EXIT
  install -m "$mode" -- "$source" "$stage/$name"
  [[ $(install_directory "$directory" existing) == "$identity" ]] || die "Install directory changed: $directory"
  if ln -- "$stage/$name" . 2>/dev/null; then
    [[ ! -L $name && $name -ef $stage/$name && $(install_directory "$directory" existing) == "$identity" ]] \
      || die "Could not verify publication: $destination"
    return
  fi
  if [[ -f $name && ! -L $name && ( $mode != 0755 || -x $name ) ]] &&
    cmp -s -- "$source" "./$name" && [[ $(install_directory "$directory" existing) == "$identity" ]]; then
    return
  fi
  if [[ -e $name || -L $name ]]; then
    die "Refusing to overwrite $destination. Move the existing entry aside and retry if you want this release."
  fi
  die "Could not publish $destination. Check the destination permissions and filesystem."
)


# Read only the expected verified archive member; never extract archive paths.
(unset TAR_OPTIONS; tar -xOzf "$work/$asset" -- "$member") > "$work/$name" ||
  die "Could not extract $name from $asset."
[[ -s $work/$name ]] || die "Missing executable $name in $asset."
publish_file "$work/$name" "$bin_dir" 0755

printf 'Installed %s %s: %s/%s\n' "$name" "$tag" "$bin_dir" "$name"
case ":$PATH:" in
  *":$bin_dir:"*) ;;
  *) printf 'Use short command names in this terminal: export PATH=%q:"$PATH"\n' "$bin_dir";;
esac
printf 'Nothing was configured or started.\nNext: %s\n' "$setup"
}
