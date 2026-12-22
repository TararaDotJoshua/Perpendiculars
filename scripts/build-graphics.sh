#!/bin/bash
# Builds what Direct3D 12 and OpenGL in Windows need. Into target/graphics go:
#
# - MoltenVK (Vulkan on Metal) with our changes, for both
# - vkd3d-proton (Direct3D 12 on Vulkan) with our changes for macOS
#
# and into target/guest-driver Mesa's OpenGL for Windows, with a small library of ours in front of it.
#
# Run scripts/graphics.sh first; it brings the rest. This needs git, Xcode, and
#     brew install cmake ninja meson glslang
# and llvm-mingw, which compiles for Windows. Unpack it, and set LLVM_MINGW to its folder:
#     https://github.com/mstorsjo/llvm-mingw/releases (…-ucrt-macos-universal.tar.xz)
#
# The first run downloads about 450 MB from GitHub into target/graphics-build.
set -euo pipefail
cd "$(dirname "$0")/.."

out=$PWD/target/graphics
guest=$PWD/target/guest-driver
work=$PWD/target/graphics-build
patches=$PWD/graphics
jobs=${JOBS:-$(sysctl -n hw.ncpu)}
export MACOSX_DEPLOYMENT_TARGET=15.0
# Otherwise the libraries contain the paths of their source, and with those the name of who built them.
for language in C CXX OBJC OBJCXX; do
	export ${language}FLAGS="-ffile-prefix-map=$work=/graphics -Wno-everything"
done

stop() {
	echo "$1" >&2
	exit 1
}
mingw=${LLVM_MINGW:-}/bin
widl=$mingw/aarch64-w64-mingw32-widl
[ -x "$widl" ] || stop "Set LLVM_MINGW to the folder of llvm-mingw. The first lines of this script say where to get it."
for tool in cmake ninja meson glslang; do
	command -v "$tool" >/dev/null || stop "There is no $tool. Install it with: brew install $tool"
done
[ -d "$out/MoltenVK.framework" ] && [ -d "$guest" ] || stop "Run scripts/graphics.sh first."

# Gets one version of a project, with our changes on it: fetch NAME ADDRESS COMMIT PATCH
fetch() {
	local folder=$work/$1
	if [ "$(git -C "$folder" rev-parse HEAD 2>/dev/null)" != "$3" ] || [ ! -d "$folder/.git" ]; then
		mkdir -p "$folder"
		git -C "$folder" init --quiet
		git -C "$folder" fetch --quiet --depth 1 "$2" "$3"
		git -C "$folder" checkout --quiet --force FETCH_HEAD
		git -C "$folder" submodule --quiet update --init --recursive --depth 1
	fi
	# Starts over from their version, so that a changed patch works too.
	git -C "$folder" checkout --quiet --force HEAD -- .
	git -C "$folder" clean --quiet --force -d
	git -C "$folder" apply --whitespace=nowarn "$4"
}

fetch moltenvk https://github.com/utmapp/MoltenVK.git \
	b5680e33d7dca891667adea0b4c35ffe905d1a66 "$patches/moltenvk.patch"
fetch spirv-cross https://github.com/utmapp/SPIRV-Cross.git \
	84173e8d2ba913b65276062d90e8c19dcbc0136d "$patches/spirv-cross.patch"
fetch vkd3d-proton https://github.com/HansKristian-Work/vkd3d-proton.git \
	16ff748bd71a8662ac993fdf66f79370357608c4 "$patches/vkd3d-proton.patch"

echo "Building MoltenVK"
CPM_SOURCE_CACHE=$work/packages cmake -S "$work/moltenvk" -B "$work/moltenvk-build" -G Ninja --log-level=ERROR \
	-DCMAKE_BUILD_TYPE=Release -DBUILD_SHARED_LIBS=ON \
	-DCMAKE_OSX_ARCHITECTURES=arm64 -DCMAKE_OSX_DEPLOYMENT_TARGET="$MACOSX_DEPLOYMENT_TARGET" \
	-DMVK_USE_METAL_PRIVATE_API=ON -DCPM_SPIRV-Cross_SOURCE="$work/spirv-cross" >/dev/null
ninja -C "$work/moltenvk-build" -j "$jobs" --quiet

echo "Building vkd3d-proton"
cat >"$work/tools.ini" <<END
[binaries]
c = 'clang'
cpp = 'clang++'
widl = '$widl'
END
if [ ! -f "$work/vkd3d-proton-build/build.ninja" ]; then
	meson setup "$work/vkd3d-proton-build" "$work/vkd3d-proton" --native-file "$work/tools.ini" \
		--buildtype release -Denable_tests=false >/dev/null
fi
ninja -C "$work/vkd3d-proton-build" -j "$jobs" --quiet

# Without the names of our folders, and with a new signature, because the changes break the old one.
put() {
	mkdir -p "$(dirname "$2")"
	cp "$1" "$2.new"
	strip -x "$2.new" 2>/dev/null
	install_name_tool -id "$3" "$2.new" 2>/dev/null
	codesign --force --sign - "$2.new" 2>/dev/null
	mv "$2.new" "$2"
}
put "$work/moltenvk-build/MoltenVK/libMoltenVK.dylib" "$out/MoltenVK.framework/Versions/A/MoltenVK" \
	@rpath/MoltenVK.framework/MoltenVK
codesign --force --sign - "$out/MoltenVK.framework" 2>/dev/null
rm -rf "$out/direct3d12"
for part in d3d12 d3d12core; do
	put "$work/vkd3d-proton-build/libs/$part/libvkd3d-proton-$part.dylib" "$out/direct3d12/libvkd3d-proton-$part.dylib" \
		"@rpath/libvkd3d-proton-$part.dylib"
done

echo "Adding OpenGL for Windows"
# Mesa for one kind of processor: mesa NAME SHA-256
mesa() {
	local file=$work/mesa-$1.7z folder=$work/mesa-$1
	[ -f "$file" ] || curl -fsSL -o "$file" \
		"https://github.com/mmozeiko/build-mesa/releases/download/26.3.2/mesa-zink-$1-26.3.2.7z"
	echo "$2  $file" | shasum -a 256 -c - >/dev/null || stop "$file is not the expected version. Delete it to try again."
	mkdir -p "$folder"
	# macOS can unpack this kind too.
	tar -xf "$file" -C "$folder" opengl32.dll
	cp "$folder/opengl32.dll" "$guest/mesadrv-$1.dll"
}
mesa arm64 6b72eb9765e9c8905110a10b5dff93203395d15c5b69691ad933767dda1e411c
mesa x64 7ee37f64f6aeff707b9c7f230ee10ff31078972125016e940b8c715c133fd842
for kind in aarch64 arm64ec; do
	"$mingw/$kind-w64-mingw32-clang" -O2 -c "$patches/opengl-driver.c" -o "$work/opengl-$kind.o"
done
"$mingw/arm64ec-w64-mingw32-clang" -marm64x -shared -s "$work"/opengl-{aarch64,arm64ec}.o -o "$guest/mesadrv.dll" -lwinmm
echo "Ready: MoltenVK.framework and direct3d12 in $out, and mesadrv*.dll in $guest"
