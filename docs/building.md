# Building

Needs Rust 1.89 or later, Xcode's command line tools, and OpenSSL 3 (`brew install openssl@3`).

```sh
scripts/build-firmware.sh        # once, for Windows: about 500 MB of source, or the copy in $EDK2
scripts/graphics.sh UTM.dmg viogpu3d-arm64x-signed.zip   # once, for 3D; the script says where to get them
scripts/app.sh --release         # makes dist/Perpendiculars.app
```

`scripts/build.sh --release` builds only the command line programs. Both scripts sign the programs that
run VMs with the entitlements that macOS requires. A plain `cargo build` removes these signatures. The
first build downloads the source of libtpms (1.4 MB), and the firmware needs Rust's `llvm-tools`.

macOS forgets Full Disk Access after each build unless `PERP_SIGN_IDENTITY` names a certificate.

## The disk image

`scripts/dmg.sh` builds the app and puts it on `dist/Perpendiculars-VERSION.dmg`. It takes the paths of your home folder out
of the programs, and stops if one is left.

## What else is needed

| Folder | What is in it | From |
|---|---|---|
| `target/firmware` | UEFI firmware for Windows | `scripts/build-firmware.sh`. `firmware/` holds our changes to EDK2 and the certificates that Secure Boot trusts |
| `target/graphics` | Libraries that draw on the Mac | `scripts/graphics.sh` |
| `target/guest-driver` | The graphics driver for Windows, signed by Microsoft | `scripts/graphics.sh` |
| `target/libtpms-…` | Source of the TPM | `scripts/fetch-libtpms.sh`, which `scripts/build.sh` runs |

Without the graphics folders, everything works except 3D. Their licences are in [THIRD_PARTY.md](../THIRD_PARTY.md).
