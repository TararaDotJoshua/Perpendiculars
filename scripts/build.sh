#!/bin/sh
# Builds every program and signs the two VM processes with the entitlement that each needs, without
# which macOS refuses to run VMs. Plain `cargo build` drops those signatures again.
#
#   scripts/build.sh              debug build in target/debug
#   scripts/build.sh --release    release build in target/release
#
# PERP_SIGN_IDENTITY picks a certificate. The default, "-", signs for this Mac only.
set -eu
cd "$(dirname "$0")/.."

# Homebrew's rustup is not on the PATH by default.
command -v cargo >/dev/null || PATH="/opt/homebrew/opt/rustup/bin:$PATH"

profile=debug
for argument in "$@"; do
	[ "$argument" = --release ] && profile=release
done
scripts/fetch-libtpms.sh
cargo build --workspace "$@"

for engine in perp-vm-apple perp-vm-hv; do
	codesign --force --sign "${PERP_SIGN_IDENTITY:--}" \
		--entitlements "crates/$engine/entitlements.plist" \
		"${CARGO_TARGET_DIR:-target}/$profile/$engine"
done
echo "Ready: ${CARGO_TARGET_DIR:-target}/$profile/perp"
