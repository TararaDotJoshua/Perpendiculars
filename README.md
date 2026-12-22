<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg">
    <img src="assets/logo-light.svg" alt="Perpendiculars" width="420">
  </picture>
</p>

<p align="center">
  <b>Windows 11, Linux and macOS on Apple silicon. Free, open source, and with its own engine in Rust.</b>
</p>

<p align="center">
  <a href="https://github.com/TararaDotJoshua/Perpendiculars/releases"><img src="https://img.shields.io/github/v/release/TararaDotJoshua/Perpendiculars?include_prereleases&label=download&color=2FD3A0&labelColor=16213E" alt="Download"></a>
  <a href="https://github.com/TararaDotJoshua/Perpendiculars/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/TararaDotJoshua/Perpendiculars/ci.yml?label=tests&labelColor=16213E" alt="Tests"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL%203.0-2FD3A0?labelColor=16213E" alt="License: GPL 3.0"></a>
</p>

Perpendiculars runs virtual machines from the menu bar or the command line. For Windows it does not use QEMU: the disk, USB,
network, sound and screen of the virtual computer are its own code, on top of Apple's Hypervisor.framework.

<p align="center"><img src="assets/panel.png" alt="The panel in the menu bar, with a Windows machine and its settings" width="340"></p>

> [!WARNING]
> **This is an early version.** It has been used on one Mac only (M1 Pro, macOS 27.3). Keep copies of what matters to you.

## What works

- **3D in Windows.** Direct3D 11 and 12, OpenGL 4.6 and Vulkan run on the Mac's graphics card, with a driver that Microsoft has
  signed.
- **Windows apps as Mac windows.** Each window by itself, among those of the Mac, and programs in Spotlight and the Dock.
- **Animations made for these windows.** They open, close, zoom and go into the Dock the way Mac windows do, instead of with
  Windows' own animations, and moving them is smooth at 120 Hz.
- **One clipboard.** Text, formatted text, pictures and files, both ways.
- **Your files in Windows.** The Mac as drive M:, read-only if you like, and "Open with Perpendiculars" in the Finder.
- **A complete Windows 11 PC.** Secure Boot is on, and a TPM 2.0 is built in.
- **Snapshots** in a fraction of a second, and copies of machines that take no space at first.
- **Made for scripts.** `perp exec win -- cmd /c ver` runs in Windows and gives you its output and exit code.

## Numbers

Measured on a MacBook Pro with M1 Pro (10 cores, 32 GB) and macOS 27.3. [How, and what they leave out](docs/performance.md).

| | |
|---|---|
| Processor, compared with the Mac itself | **94%** with one core, **95%** with all ten |
| Windows 11, from "start" to the lock screen | **7 to 12 s** |
| Linux, from "start" to its first program | **0.3 s** |
| Direct3D 11 in step with the screen | **120 pictures a second** |
| From a key press in Notepad to the new picture | **13 to 32 ms** |
| A Windows window behind the hand that moves it | **20 ms** |
| Snapshot of a 64 GB Windows machine | **0.03 s** |
| Tests | **342**, all without a guest |

## Install

1. Download the disk image from [Releases](https://github.com/TararaDotJoshua/Perpendiculars/releases) and drag Perpendiculars into Applications.
2. Open it. The app is not notarized by Apple yet, so macOS refuses at first: go to **System Settings › Privacy & Security** and
   choose **Open Anyway**.
3. Click the mark in the menu bar, then **+**, and pick an installation disc.

You need a Mac with Apple silicon and macOS 15 or later. For Windows, bring an ISO of
[Windows 11 for Arm](https://www.microsoft.com/software-download/windows11arm64) and your own licence.

After installing Windows, open the disc "Perpendiculars Tools" in it and run **Set up**. That brings 3D, the clipboard, separate
windows and drive M:. After an update from 0.1.0, run it again to get OpenGL. Everything else is in [the guide](docs/usage.md).

Or from the command line:

```sh
perp create win --os windows --iso win11-arm64.iso
perp start win
```

## What does not work yet

- Some parts of Direct3D 12 and OpenGL ([which ones](docs/usage.md#windows)), and OpenGL in 32-bit programs
- Microphone, USB devices of the Mac, and printers
- Suspending a machine to disk, and snapshots while it runs
- Sound in Linux and macOS machines
- Large CAD models open and look right, but turning them is choppy: Autodesk Fusion with an assembly of over 700 parts
  draws about 13 pictures a second compared to 50 natively on the MacBook Pro M1 Pro (Most likely translation lag)
- Windows programs that use the full screen have not been tested

## How it works

```
app, perp ── perpd ─┬─ perp-vm-apple   macOS and Linux, on Virtualization.framework
                    └─ perp-vm-hv      Windows, on Hypervisor.framework and our own hardware
```

Each machine is a process of its own, so a crash stops only that one. [The architecture](docs/architecture.md) explains the parts and
the odd choices.

## Take part

[Build it](docs/building.md), [test it](docs/testing.md), and read [how to contribute](CONTRIBUTING.md). The most useful reports right now:
which Mac you have, and which Windows program does not work. Report security problems [in private](SECURITY.md).

## License

Copyright © 2026 Joshua Tarara. Perpendiculars is free software under the [GNU General Public License 3.0](LICENSE). It builds on
[the work of others](THIRD_PARTY.md), above all UTM, DXMT, virglrenderer, MoltenVK, EDK2 and libtpms.

Perpendiculars is an independent project. It is not affiliated with Parallels International GmbH, Microsoft or Apple, or with other
projects of the same name. Windows is a trademark of Microsoft, and Mac and macOS are trademarks of Apple.
