#!/bin/sh
set -eu

root=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
case "$(uname -s)" in
  Darwin) os=macos ;;
  Linux) os=linux ;;
  *) echo "Supported systems: macOS and Linux" >&2; exit 1 ;;
esac
case "$(uname -m)" in
  arm64|aarch64) arch=arm64 ;;
  x86_64|amd64) arch=amd64 ;;
  *) echo "Supported architectures: arm64 and x86_64" >&2; exit 1 ;;
esac
src="$root/bin/$os-$arch"
if [ ! -f "$src/herdr-box" ]; then
  echo "herdr-box binary missing in $src" >&2
  exit 1
fi
prefix=${HERDR_BOX_PREFIX:-"$HOME/.local"}
mkdir -p "$prefix/bin"
prefix=$(CDPATH= cd -- "$prefix" && pwd)
dest="$prefix/lib/herdr-box/$os-$arch/0.1.0"
link="$prefix/bin/herdr-box"
if [ -L "$link" ]; then
  case "$(readlink "$link")" in
    "$prefix/lib/herdr-box/"*) ;;
    *) echo "Existing command points outside $prefix/lib/herdr-box: $link" >&2; exit 1 ;;
  esac
elif [ -e "$link" ]; then
  echo "Existing command already occupies $link" >&2
  exit 1
fi
mkdir -p "$dest"
stage=$(mktemp -d "$dest/.install-XXXXXXXX")
trap 'rm -rf "$stage"' EXIT
cp "$src/herdr-box" "$stage/herdr-box"
chmod 755 "$stage/herdr-box"
mv -f "$stage/herdr-box" "$dest/herdr-box"
ln -s "$dest/herdr-box" "$stage/entry"
mv -f "$stage/entry" "$link"
printf '%s\n' "Installed $link" "From the directory containing service.yaml, run $link up"
