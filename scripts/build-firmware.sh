#!/bin/bash
# Builds the UEFI firmware for Engine B from TianoCore's EDK2 into target/firmware.
#
# Needs git, python3, Xcode's command line tools, and Rust's linker and object tools:
#     rustup component add llvm-tools
# The first run downloads about 500 MB of source code from GitHub. To use a copy that you have
# already, set EDK2.
set -euo pipefail
cd "$(dirname "$0")/.."
command -v cargo >/dev/null || PATH="/opt/homebrew/opt/rustup/bin:$PATH"

version=edk2-stable202611
out=$PWD/target/firmware
patch=$PWD/firmware/edk2.patch
edk2=${EDK2:-$out/edk2}
tools=$out/tools
mkdir -p "$tools"

if [ ! -d "$edk2" ]; then
	git clone --quiet --depth 1 --branch "$version" https://github.com/tianocore/edk2.git "$edk2"
	git -C "$edk2" submodule --quiet update --init --depth 1 \
		BaseTools/Source/C/BrotliCompress/brotli \
		CryptoPkg/Library/MbedTlsLib/mbedtls \
		CryptoPkg/Library/OpensslLib/openssl \
		MdeModulePkg/Library/BrotliCustomDecompressLib/brotli \
		MdePkg/Library/ArmTransferListLib/libtl \
		MdePkg/Library/BaseFdtLib/libfdt \
		MdePkg/Library/MipiSysTLib/mipisyst \
		RedfishPkg/Library/JsonLib/jansson \
		SecurityPkg/DeviceSecurity/SpdmLib/libspdm
fi
if ! git -C "$edk2" apply --reverse --check "$patch" 2>/dev/null; then
	git -C "$edk2" apply "$patch"
fi

# EDK2 wants LLVM's own tools. macOS has the compiler, and Rust brings the rest.
sysroot=$(rustc --print sysroot)
rust=$sysroot/lib/rustlib/$(rustc -vV | sed -n 's/^host: //p')/bin
ln -sf /usr/bin/clang "$tools/clang"
cat >"$tools/ld.lld" <<END
#!/bin/sh
exec "$rust/rust-lld" -flavor gnu "\$@"
END
cat >"$tools/llvm-objcopy" <<END
#!/bin/sh
DYLD_FALLBACK_LIBRARY_PATH="$sysroot/lib" exec "$rust/rust-objcopy" "\$@"
END
cat >"$tools/llvm-ar" <<'END'
#!/usr/bin/env python3
"""Creates a GNU archive without an index, which LLD does not need: llvm-ar cr OUT IN..."""
import os
import sys

arguments = []
for argument in sys.argv[1:]:
    if argument.startswith("@"):
        with open(argument[1:]) as file:
            arguments += file.read().split()
    else:
        arguments.append(argument)


def header(name, size):
    fields = [(name, 16), (b"0", 12), (b"0", 6), (b"0", 6), (b"644", 8), (b"%d" % size, 10)]
    return b"".join(value.ljust(width) for value, width in fields) + b"`\n"


names, members = b"", b""
for path in arguments[2:]:
    with open(path, "rb") as file:
        data = file.read()
    members += header(b"/%d" % len(names), len(data)) + data + b"\n" * (len(data) % 2)
    names += os.path.basename(path).encode() + b"/\n"
names += b"\n" * (len(names) % 2)
with open(arguments[1], "wb") as file:
    file.write(b"!<arch>\n" + header(b"//", len(names)) + names + members)
END
chmod +x "$tools"/{ld.lld,llvm-objcopy,llvm-ar}

export WORKSPACE=$edk2 PATH="$tools:$PATH" CLANGDWARF_BIN="$tools/"
export PYTHON_COMMAND=python3 PYTHONWARNINGS=ignore
target=${1:-RELEASE}
log=$out/build.log
cd "$edk2"
make -C BaseTools/Source/C -j8 >"$log" 2>&1 || { tail -20 "$log"; exit 1; }
set -- # `edksetup.sh` would read our arguments.
set +eu
. ./edksetup.sh >/dev/null
set -eu
build -a AARCH64 -t CLANGDWARF -b "$target" -p ArmVirtPkg/ArmVirtQemu.dsc -n 8 \
	-D TPM2_ENABLE=TRUE -D SECURE_BOOT_ENABLE=TRUE -D NETWORK_ENABLE=FALSE \
	>>"$log" 2>&1 || { grep -E 'error' "$log" | tail -20; echo "See $log"; exit 1; }
cp "Build/ArmVirtQemu-AArch64/${target}_CLANGDWARF/FV/QEMU_EFI.fd" "$out/code.fd"
cp "Build/ArmVirtQemu-AArch64/${target}_CLANGDWARF/FV/QEMU_VARS.fd" "$out/variables.fd"
echo "Ready: $out/code.fd"
