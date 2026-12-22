#!/bin/sh
# Puts together what Windows needs for 3D, from two files of the UTM project:
#
#   scripts/graphics.sh UTM.dmg viogpu3d-arm64x-signed.zip
#
# Download them first (305 MB and 2.8 MB):
#   https://github.com/utmapp/UTM/releases/download/v5.0.9-2/UTM.dmg
#   https://github.com/utmapp/viogpu-wddm/releases/download/v0.6/viogpu3d-arm64x-signed.zip
#
# This makes target/graphics, the libraries that draw on the Mac, and target/guest-driver, the driver
# that Microsoft signed. Apple's D3DMetal is left out, because its licence does not allow this use.
set -eu
[ $# -eq 2 ] || { sed -n '2,11s/^# \{0,1\}//p' "$0" >&2; exit 1; }
check() {
	echo "$2  $1" | shasum -a 256 -c - >/dev/null || { echo "$1 is not the expected version." >&2; exit 1; }
}
check "$1" 1a76ddcf61ab424a5ae1d1b68a16a9b2e84b748716afce905ee77740d8e86127
check "$2" 723131a1d0a8b7f01037b7efe3b6ac7b90f034734460885fba0edd7d8c75425f
target=$(cd "$(dirname "$0")/.." && pwd)/target

work=$(mktemp -d)
trap 'hdiutil detach -quiet "$work/disc" 2>/dev/null || true; rm -rf "$work"' EXIT
mkdir -p "$work/disc" "$work/driver" "$work/graphics/vulkan" "$work/guest-driver" "$target"
hdiutil attach -readonly -nobrowse -mountpoint "$work/disc" "$1" >/dev/null
ditto -x -k "$2" "$work/driver"

contents="$work/disc/UTM.app/Contents"
for name in virglrenderer.1 epoxy.0 EGL GLESv2 dxmt-native MoltenVK vulkan.1 vulkan_kosmickrisp zstd.1; do
	cp -R "$contents/Frameworks/$name.framework" "$work/graphics/"
done
server="$work/graphics/virgl_render_server"
cp "$contents/XPCServices/QEMUHelper.xpc/Contents/MacOS/QEMURenderServer.app/Contents/MacOS/QEMURenderServer" "$server"
chmod u+w "$server"
# It looks for the libraries next to itself. The change breaks its signature, so it gets a new one.
install_name_tool -add_rpath @executable_path "$server" 2>/dev/null
codesign --force --sign - "$server" 2>/dev/null
printf '%s' '{"file_format_version":"1.0.0","ICD":{"library_path":"../MoltenVK.framework/MoltenVK","api_version":"1.4.0","is_portability_driver":true}}' \
	>"$work/graphics/vulkan/MoltenVK_icd.json"

folder=$(dirname "$(find "$work/driver" -name viogpu3d.inf | head -1)")
find "$folder" -maxdepth 1 -type f -exec cp {} "$work/guest-driver/" \;

for part in graphics guest-driver; do
	rm -rf "${target:?}/$part"
	mv "$work/$part" "$target/$part"
done
echo "Ready: $target/graphics and $target/guest-driver"
