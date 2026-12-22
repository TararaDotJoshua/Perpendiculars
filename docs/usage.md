# Using Perpendiculars

## The app

Perpendiculars lives in the menu bar. For each machine it shows sliders for processor cores
and memory, how many cores are busy, and buttons to start, show, pause, restart and stop it. New sizes
count from the machine's next start or restart, because Windows cannot change them while it runs. The
command line tool is inside, at `Contents/MacOS/perp`.

## The command line

`perp` is inside the app. To have it everywhere:

```sh
sudo mkdir -p /usr/local/bin
sudo ln -s /Applications/Perpendiculars.app/Contents/MacOS/perp /usr/local/bin/perp
```

```sh
perp create ubuntu --iso ubuntu-arm64.iso --cpus 4 --memory 4G --disk 64G
perp start ubuntu                # opens a window; --headless does not
perp stop ubuntu                 # asks the guest to shut down; --force cuts the power
perp set ubuntu --eject          # after installing, start from the disk

perp create cloud --disk-image server-arm64.raw
perp start cloud --headless
perp console cloud               # serial console; Ctrl-] leaves it

perp create win --os windows --iso win11-arm64.iso
perp start win                   # press a key when the DVD asks for one
perp set win --cpus 10 --memory 16G --mac-files read-only

perp create mac --ipsw UniversalMac_Restore.ipsw
perp start mac
```

A Windows with the tools from its disc ("Windows" below) can do more:

```sh
perp apps win                    # programs that can be opened
perp open win paint              # starts the machine if it is off
perp open win paint plan.png     # with a file of the Mac
perp open win part.step          # with the program that Windows has for it
perp exec win -- cmd /c ver      # with input, output and exit code, as the user who is signed in
perp set win --separate-windows on   # each window in Windows becomes one on the Mac
perp set win --launchers on      # a Mac app for each program, for Spotlight and the Dock
```

Snapshots need a machine that is off:

```sh
perp snapshot create win "before the update"
perp snapshot list win
perp snapshot restore win "before the update"   # what has changed since then is lost
```

Also: `list`, `info`, `pause`, `resume`, `show`, `install`, `delete` and `daemon`. Add `--json` to
any command for scripts. Errors then go to standard error as JSON, with exit code 1.

- ISOs and disk images must be for arm64, and disk images must be raw (not qcow2).
- If a VM stops right after it starts, its firmware found nothing to boot.
- Closing a VM's window leaves it running. Quitting it from the Dock asks the guest to shut down.

## Windows

You need an installation disc for Windows 11 on Arm from Microsoft (an ISO file) and your own licence for Windows. Neither is part of Perpendiculars.

After installing Windows, open the disc "Perpendiculars Tools" in it and run "Set up". That installs the
graphics driver and OpenGL, adds the Mac's files as drive M:, sets the clock to follow the Mac, turns hibernation off, and
starts the agent for clipboard, windows and programs. Windows Security may say that it checks the agent for some
seconds, because it does not know the program. The agent
updates itself with the app. The rest needs "Set up" again.

- **3D**: Direct3D 11, Direct3D 12, OpenGL and Vulkan go to the Mac's graphics card. The
  desktop runs on it and follows the window's size. The driver is UTM's `viogpu3d`, signed by Microsoft, so Secure Boot stays on.
- **Direct3D 12** is new. Of vkd3d-proton's 599 tests, about 440 pass in Windows. Triangles, textures, compute and geometry
  shaders work. Tessellation of rectangles and lines, ray tracing, video formats, and some ways to copy between pictures and
  buffers do not, and a program that uses them can crash. Direct3D 12 cannot open a picture
  that Direct3D 11 shares, because the signed Windows driver (0.6) does not support it. Browsers need that for
  WebGPU, which Edge does not offer by itself. WebGL works.
- **OpenGL**: "Set up" installs Mesa's Zink for all Arm and Intel programs. They get OpenGL 4.6 with geometry, tessellation and
  compute shaders. `MESA_GL_VERSION_OVERRIDE` in a program's environment changes the version. Not right yet:
  - What a program collects with transform feedback stays empty.
  - Smooth lines have hard edges. Smoothing the whole picture (MSAA) works.
  - Textures have no border in a colour of the program's choice, and buffer textures no format with three 32-bit parts.
  - Programs with 32 bits only get Windows' own OpenGL 1.1, which draws on the processor.
- **Mac files**: off at first. When on, any program in Windows can reach whatever you can on the Mac,
  and that includes malware. "Read only" keeps it from changing anything. For protected folders, macOS
  also wants Full Disk Access for the app. After turning it on while Windows runs, open drive M: once in
  Explorer: until then, other programs do not find it.
- **Files from the Finder**: right-click a file and choose Services > "Open with Perpendiculars". It opens with the
  program that Windows has for it, in the machine that is on. This needs "Mac files".
- **Clipboard**: text, formatted text, pictures and files can be copied on one side and pasted on the other.
  `perp set NAME --clipboard both|mac-to-guest|guest-to-mac|off`, or "Clipboard" in the app. The Mac's
  clipboard is only read while the machine's window is active, and never when a password manager has marked
  the content as secret. While a large file from Windows is pasted on the Mac, the machine's window stands
  still.
- **Separate windows**: Windows' desktop and taskbar are hidden, and each window is one of the Mac's. The
  machine's own window comes back for the lock screen and for questions that need an administrator. A
  covered window has no picture of its hidden part, which Mission Control shows. The Mac animates how
  windows open, zoom and go into the Dock, and Windows' own animations for that are off meanwhile. Alt+Tab
  switches between windows without showing their list.
- **Keyboard**: the left Command key is Control in Windows, so Command-C copies there too. The right one is
  the Windows key. `perp set NAME --mac-shortcuts off` makes both the Windows key.
- **Sudden loss of power**: what Windows wrote in the last second may be missing then. What is there is in the
  right order.
- **Retina**: `perp set NAME --retina on`, or "Retina sharpness" in the app, has Windows draw every pixel of
  the screen. Windows does not enlarge its text and buttons by itself then: set the scale to 200% in its
  display settings.
- **Files of a machine**: its disk, `variables.fd` and `tpm` belong together. Without its TPM, Windows cannot
  unlock an encrypted disk. The TPM's file holds the guest's secrets without encryption.
- `perp create NAME --os windows --copy-of FOLDER` copies a machine that is off. The copy shares the space
  of the original until one of them changes.
- The network reaches the internet and the local network, but not programs that listen only on the Mac
  itself. Windows has a driver for the adapter once it is installed, but its installer does not.
- Sound plays only: there is no microphone yet, and Engine A has no sound at all. `--sound off` mutes a machine.
- The Mac stays awake while a machine works hard for a while, such as in a long simulation. An idle one lets it sleep.

### If Windows offers to repair itself

Before "Set up" has run, Windows saves a part of itself when it shuts down ("fast startup") and cannot use that at the
next start. It counts such starts as failed. After a few in a row it shows "Your device ran into a problem and couldn't be
repaired". Nothing is damaged: press Return, choose "Continue", and then run "Set up" from the disc "Perpendiculars
Tools", which turns fast startup off.
