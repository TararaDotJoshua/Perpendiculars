#!/bin/sh
# Builds the menu bar app with everything it needs inside.
#
#   scripts/app.sh              with the debug programs, in target/debug/Perpendiculars.app
#   scripts/app.sh --release    with the release programs, in dist/Perpendiculars.app
#
# Needs target/firmware (scripts/build-firmware.sh). Windows gets 3D only with target/graphics and
# target/guest-driver.
# PERP_SIGN_IDENTITY picks a certificate, as in scripts/build.sh. With the default, macOS forgets
# permissions such as Full Disk Access after each build.
set -eu
cd "$(dirname "$0")/.."
profile=debug
for argument in "$@"; do
	[ "$argument" = --release ] && profile=release
done
scripts/build.sh "$@"

built=${CARGO_TARGET_DIR:-target}/$profile
[ "$profile" = release ] && folder=dist || folder=$built
app=$folder/Perpendiculars.app
new=$folder/.Perpendiculars.app
sign() { codesign --force --sign "${PERP_SIGN_IDENTITY:--}" "$@"; }

rm -rf "$new"
machine="$new/Contents/Helpers/Virtual Machine.app"
mkdir -p "$new/Contents/MacOS" "$new/Contents/Resources/firmware" "$machine/Contents/MacOS" "$machine/Contents/Resources"
cp app/Info.plist "$new/Contents/"
cp app/Machine-Info.plist "$machine/Contents/Info.plist"
cp assets/AppIcon.icns "$new/Contents/Resources/"
cp assets/AppIcon.icns "$machine/Contents/Resources/"
cp -R LICENSE THIRD_PARTY.md licenses "$new/Contents/Resources/"
swiftc -swift-version 6 -O -parse-as-library -target arm64-apple-macosx15.0 \
	-module-name Perpendiculars -o "$new/Contents/MacOS/Perpendiculars" app/Sources/*.swift
for program in perp perpd perp-launcher perp-vm-apple; do
	cp "$built/$program" "$new/Contents/MacOS/"
done
cp "$built/perp-vm-hv" "$built/perp-tpm" "$machine/Contents/MacOS/"
cp target/firmware/code.fd target/firmware/variables.fd "$new/Contents/Resources/firmware/"
for part in graphics guest-driver; do
	if [ -d "target/$part" ]; then
		# Shares the space of the original.
		cp -Rc "target/$part" "$new/Contents/Resources/"
	fi
done
graphics="$new/Contents/Resources/graphics"
if [ -d "$graphics" ]; then
	# They stand in front of DXMT and MoltenVK, which are next to them.
	for part in direct3d vulkan; do
		cp "$built/libperp_$part.dylib" "$graphics/perp-$part.dylib"
		# Cargo leaves the full path of the build in here.
		install_name_tool -id "@rpath/perp-$part.dylib" "$graphics/perp-$part.dylib" 2>/dev/null
		sign "$graphics/perp-$part.dylib"
	done
	# scripts/build-graphics.sh makes these.
	sign "$graphics/MoltenVK.framework"
	for part in "$graphics"/direct3d12/*.dylib; do
		[ -e "$part" ] && sign "$part"
	done
	printf '%s' '{"file_format_version":"1.0.0","ICD":{"library_path":"../perp-vulkan.dylib","api_version":"1.4.0","is_portability_driver":true}}' \
		>"$graphics/vulkan/perp-vulkan.json"
fi

for program in "$new/Contents/MacOS/perp" "$new/Contents/MacOS/perpd" "$new/Contents/MacOS/perp-launcher" "$machine/Contents/MacOS/perp-tpm"; do
	sign "$program"
done
sign --entitlements crates/perp-vm-hv/entitlements.plist "$machine"
sign "$new"

# A running copy keeps its files until it quits.
rm -rf "$app"
mv "$new" "$app"
echo "Ready: $app"
