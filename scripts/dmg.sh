#!/bin/bash
# Builds the app and puts it on a disk image for others: dist/Perpendiculars-VERSION.dmg
#
# Needs target/firmware, target/graphics and target/guest-driver, complete with what
# scripts/build-graphics.sh makes. Replaces dist/Perpendiculars.app. The app is not notarized, and so
# macOS asks before it opens it. Without PERP_SIGN_IDENTITY, nothing in it tells who built it.
set -euo pipefail
cd "$(dirname "$0")/.."
for part in firmware/code.fd graphics/direct3d12 guest-driver/viogpu3d.inf guest-driver/mesadrv.dll; do
	[ -e "target/$part" ] || { echo "target/$part is missing. See docs/building.md" >&2; exit 1; }
done
version=$(plutil -extract CFBundleShortVersionString raw app/Info.plist)

# Programs contain the paths of their source, and with those the name of who built them.
root=$PWD
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$HOME=/home --remap-path-prefix=$root=/perpendiculars"
export CFLAGS="${CFLAGS:-} -ffile-prefix-map=$HOME=/home -ffile-prefix-map=$root=/perpendiculars"
scripts/app.sh --release
if grep -rlaF "$HOME/" dist/Perpendiculars.app; then
	echo "These files still contain your home folder's path." >&2
	exit 1
fi
codesign --verify --deep --strict dist/Perpendiculars.app

work=$(mktemp -d)
chmod 755 "$work"
trap 'rm -rf "$work"' EXIT
cp -Rc dist/Perpendiculars.app "$work/"
ln -s /Applications "$work/Applications"
image=dist/Perpendiculars-$version.dmg
rm -f "$image"
hdiutil create -quiet -volname "Perpendiculars $version" -srcfolder "$work" -fs APFS -format ULFO "$image"
(cd dist && shasum -a 256 "$(basename "$image")" | tee "$(basename "$image").sha256")
echo "Ready: $image"
