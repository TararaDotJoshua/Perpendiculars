#!/bin/sh
# Downloads the source of libtpms (1.4 MB), which provides the TPM of Engine B's guests, unless it is
# already in target/. The checksum makes sure that it is always the same.
set -eu
cd "$(dirname "$0")/.."

version=0.10.3
checksum=624b1bb12f0c491c1bcad7ea5255997a3b2620a05daae3d6ad0f803891cb4723
[ -d "target/libtpms-$version" ] && exit

mkdir -p target
download=$(mktemp -d target/libtpms.XXXXXX)
trap 'rm -rf "$download"' EXIT
curl -sSfL -o "$download/source.tar.gz" \
	"https://codeload.github.com/stefanberger/libtpms/tar.gz/refs/tags/v$version"
echo "$checksum  $download/source.tar.gz" | shasum -a 256 -c - >/dev/null
tar -xzf "$download/source.tar.gz" -C "$download"
mv "$download/libtpms-$version" target/
