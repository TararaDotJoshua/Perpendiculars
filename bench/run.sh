#!/bin/bash
# Compares a Linux guest of Engine B with the Mac itself: processors, memory, disk and start-up time.
#
#   scripts/build.sh --release && bench/run.sh
#
# Needs Rust's linux target: rustup target add aarch64-unknown-linux-musl
# Downloads Alpine Linux's kernel (about 55 MB) into target/bench. Takes about a minute.
# Quit other programs first: whatever else is busy changes the numbers.
set -euo pipefail
cd "$(dirname "$0")/.."
command -v cargo >/dev/null || PATH="/opt/homebrew/opt/rustup/bin:$PATH"
engine=${ENGINE:-target/release/perp-vm-hv}
cpus=${CPUS:-$(sysctl -n hw.ncpu)}
mib=${MIB:-1024}
alpine=v3.25
out=$PWD/target/bench
mkdir -p "$out/root/usr/bin"

# The start-up files bring busybox, and the package brings the kernel and its NVMe driver.
source=https://dl-cdn.alpinelinux.org/alpine/$alpine
fetch() { [ -f "$out/$2" ] || { curl -sSfL -o "$out/$2.part" "$1" && mv "$out/$2.part" "$out/$2"; }; }
fetch "$source/releases/aarch64/netboot/initramfs-virt" initramfs
if [ ! -d "$out/kernel" ]; then
	package=$(curl -sSfL "$source/main/aarch64/" | grep -oE 'linux-virt-[0-9][^"<]*apk' | head -1)
	fetch "$source/main/aarch64/$package" linux.apk
	mkdir -p "$out/kernel.part"
	tar -xzf "$out/linux.apk" -C "$out/kernel.part" 2>/dev/null
	mv "$out/kernel.part" "$out/kernel"
fi
for driver in nvme-core nvme; do
	gzip -dc "$(find "$out/kernel" -name "$driver.ko.gz")" >"$out/root/$driver.ko"
done
# The kernel has to be uncompressed. Alpine's is packed with gzip inside a small EFI program.
python3 -I - "$out/kernel/boot/vmlinuz-virt" "$out/Image" <<'END'
import struct, sys, zlib
data = open(sys.argv[1], "rb").read()
if data[4:8] == b"zimg":
    offset, size = struct.unpack_from("<II", data, 8)
    data = data[offset:offset + size]
if data[:2] == b"\x1f\x8b":
    data = zlib.decompressobj(31).decompress(data)
assert data[56:60] == b"ARMd", "not an arm64 kernel"
open(sys.argv[2], "wb").write(data)
END

rustc --edition 2024 -O -o "$out/mac" bench/bench.rs
rustc --edition 2024 -O --target aarch64-unknown-linux-musl -C linker=rust-lld \
	-o "$out/root/usr/bin/bench" bench/bench.rs
cat >"$out/root/init" <<END
#!/bin/busybox sh
/bin/busybox mkdir -p /proc /dev /sys
/bin/busybox mount -t proc proc /proc
/bin/busybox mount -t sysfs sys /sys
/bin/busybox mount -t devtmpfs dev /dev
/bin/busybox echo "GUEST READY"
/bin/busybox insmod /nvme-core.ko
/bin/busybox insmod /nvme.ko
tries=0
while [ ! -b /dev/nvme0n1 ] && [ \$tries -lt 100 ]; do /bin/busybox sleep 0.05; tries=\$((tries + 1)); done
[ "\$1" = boot ] || /usr/bin/bench $cpus /dev/nvme0n1 $mib
/bin/busybox poweroff -f
END
chmod +x "$out/root/init"
# A second archive after Alpine's own replaces its first program.
(cd "$out/root" && find . | cpio -o -H newc --quiet | gzip -1) >"$out/ours.cpio.gz"
cat "$out/initramfs" "$out/ours.cpio.gz" >"$out/initrd"

guest() {
	"$engine" linux --kernel "$out/Image" --initrd "$out/initrd" --arguments "console=ttyAMA0 quiet -- $1" \
		--disk "$out/disk.raw" --cpus "$cpus" --memory-mib 4096 --no-network </dev/null 2>/dev/null | tr -d '\r'
}

rm -f "$out/disk.raw" "$out/file.raw"
mkfile -n "${mib}m" "$out/disk.raw"
echo "== The Mac"
"$out/mac" "$cpus" "$out/file.raw" "$mib" | tee "$out/mac.txt"
echo "== The guest"
guest all | grep -E '^[a-z-]+ [0-9.]+ [A-Za-z/]+$' | tee "$out/guest.txt"
echo "== From starting the engine to the first program of the guest"
for _ in 1 2 3 4 5; do
	python3 -I - "$engine" linux --kernel "$out/Image" --initrd "$out/initrd" \
		--arguments "console=ttyAMA0 quiet -- boot" --disk "$out/disk.raw" --cpus "$cpus" \
		--memory-mib 4096 --no-network <<'END'
import subprocess, sys, time
start = time.monotonic()
guest = subprocess.Popen(sys.argv[1:], stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL)
for line in guest.stdout:
    if b"GUEST READY" in line:
        print(f"start {time.monotonic() - start:.2f} s")
        break
guest.stdout.read()
guest.wait()
END
done | sort -k2 -n | sed -n 3p | tee "$out/start.txt"
rm -f "$out/disk.raw" "$out/file.raw"
