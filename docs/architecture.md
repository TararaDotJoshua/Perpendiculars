# Architecture

Perpendiculars has two engines, because no single one of Apple's frameworks can run everything:

| | Engine A | Engine B |
|---|---|---|
| Built on | Virtualization.framework | Hypervisor.framework |
| Runs | macOS and Linux | Windows 11 on Arm |
| What we write | Settings and glue | The whole virtual computer |

Windows 11 requires a TPM, which Virtualization.framework does not offer. macOS guests need Apple's framework. Hence both.

```
app, perp ── socket ── perpd ── socket ── perp-vm-apple or perp-vm-hv   (one process for each VM)
```

| Crate | Job |
|---|---|
| `perp-config` | A VM's settings: validation, versioned upgrades, files on disk |
| `perp-proto` | Messages between the processes, as one JSON object per line |
| `perpd` | Owns every VM's state. `perp` starts it when needed |
| `perp-vm-apple` | Runs one VM on Virtualization.framework |
| `perp-cli` | The `perp` command |
| `app/` | The menu bar app, in SwiftUI. It talks to `perpd` like `perp` does |
| `perp-hv` | Safe wrapper for Hypervisor.framework |
| `perp-devices` | Virtual hardware for Engine B: PCIe, NVMe, USB, sound, flash, screen, TPM registers and more |
| `perp-gpu` | Draws for Engine B's guests with virglrenderer, and shows their screen with Metal |
| `perp-vulkan` | Stands in front of MoltenVK and adds what OpenGL in Windows needs from it |
| `graphics/` | Our changes to MoltenVK, SPIRV-Cross and vkd3d-proton, and the OpenGL driver that Windows sees |
| `perp-direct3d` | Stands in front of DXMT and corrects how Windows programs share pictures |
| `perp-smb` | Shows the Mac's files to Windows as a network drive |
| `perp-sound` | Plays what Engine B's guests play on the Mac's sound output |
| `perp-agent-proto` | Messages between Engine B and the agent in the guest |
| `perp-agent-host` | The Mac's side of the agent: clipboard, windows, programs |
| `perp-launcher` | Mac apps that each open one program of a guest |
| `agent/windows/` | The agent in Windows, in C#. Windows compiles it itself |
| `perp-net` | Connects Engine B's guests to the network with ordinary sockets |
| `perp-tpm` | The TPM of one Engine B guest, from libtpms, in a process of its own |
| `perp-vm-hv` | Engine B: runs one VM on Hypervisor.framework with our own hardware |

Only `perp-agent-host`, `perp-direct3d`, `perp-gpu`, `perp-hv`, `perp-sound`, `perp-tpm`, `perp-vm-apple` and
`perp-vulkan` contain `unsafe` code.

If `perpd` crashes, VMs keep running and the next `perpd` finds them again. If a VM's process
crashes, only that VM stops.

Everything is stored in `~/Library/Application Support/Perpendiculars`, or in `$PERP_HOME`.

## Rules

1. **The guest is hostile.** Every length, address and descriptor from a guest is checked before use.
2. **Everything on disk has a version,** so that old machines keep working.
3. **The daemon owns the state.** The app and `perp` only send requests and show answers.
4. **`unsafe` stays in few crates,** with safe types everywhere else.
5. **One process for each machine,** with only the entitlements that it needs. A crash stops one machine.

## How the parts of Engine B work

What follows was found by measuring, and explains choices that look odd in the code.

### The agent in Windows

- C# instead of Rust. Every Windows 11 has a C# compiler, so the disc and later updates carry only source, and "Set up" compiles it. Nothing else has to be downloaded or built on the Mac, which has no tools for Windows programs. The compiler knows C# 5 only.
- Port 7717 on the gateway's address. The engine answers it itself, as it does for the file server, so nothing listens on the Mac. One connection carries messages as JSON lines, and each content that is pasted gets a connection of its own, so a large file does not hold up anything.
- The program is not signed. Microsoft Defender looks at it for up to 10 seconds after each new version, and shows a notice. Windows' Smart App Control would block it where it is on, and a new Windows may turn that on by itself after evaluating for a while. **A release needs a signed agent.**

### Sound

- HD Audio, because Windows on Arm brings its driver (`hdaudbus.inf`, `hdaudio.inf`) and needs nothing installed. That driver turns message interrupts off, so the card is our only device with a level-triggered PCI line. ACPI describes it with `_PRT` and a link device, the device tree with `interrupt-map`.
- Instead of resampling, the card's own clock follows the Mac's output: it runs a little faster or slower depending on how full the buffer is. The guest takes its time from the card, so the two cannot drift apart.
- Windows prepares only 10 ms ahead, so it has to answer every interrupt within that time. macOS wakes threads of ordinary priority up to 10 ms late, whatever their quality-of-service class. Threads that the guest waits for therefore have a fixed priority, and vCPUs have it only while they are mostly idle, so that a busy guest cannot starve the Mac. The thread for sound is real-time.
- Even so, single answers come 10 to 30 ms late when the Mac is fully loaded. Three things cover that:
  - At each interrupt of the card, all vCPUs get that priority, whatever they did before. They keep it until 5 ms after the guest has answered, but not for more than 100 ms.
  - The card reads up to 10 ms later than it could: everything up to a buffer's end is read only just before that buffer's interrupt. It never reports a position beyond what it has really read.
  - The card waits for the guest. It passes no buffer's end before the guest has answered the interrupt of the one before, and then leaves it 3 ms. Afterwards it catches up. On real hardware, two interrupts that come close together look like one, and Windows then fills one buffer too few. After 100 ms without an answer the card goes on by itself.
- The price is delay: 10 ms in the card and at least 20 ms before the Mac's output.

### Clipboard

- Text, HTML, RTF, PNG, and files with their folders. Everything travels only when it is pasted.
- The Mac takes what the guest copies only while the VM's window has the focus, and for 3 seconds after. A guest in the background cannot replace what the user copied elsewhere.
- What comes from the Mac stays out of Windows' clipboard history and its cloud.
- In Windows, programs copy in several steps and fail if they find the clipboard open in between. So the agent looks only after 80 ms without a change. Looking at once made 4 of 60 quick copies fail, and others take a second.
- `NSPasteboard` asks for promised content on the main thread. While somebody pastes a large file from Windows on the Mac, the VM's window therefore stands still. A helper process would fix that.

### Separate windows

- The agent reports the windows, and the engine makes a borderless Mac window for each. It shows its part of the guest's screen with Metal, without a copy. `perp set NAME --separate-windows on` turns it on.
- While windows are apart, the guest's screen is as large as the Mac's, and a window has the same place on both. Windows' desktop and taskbar are hidden.
- While the user moves a window, the Mac leads. Its window follows the hand once per refresh, at three quarters of the time between two of them. macOS collects the places of all windows right at the refresh, and makes whoever moves one more often than that wait for up to 36 ms, which a good mouse does.
- Windows says where a window is about 1.6 ms after the pointer has moved, but its picture shows it 11 to 24 ms after that. So the guest gets one place of the pointer at a time, and the next one when the picture shows the last. In between nothing is drawn, because nobody knows where in the picture the window is. Meanwhile, each window shows what there was to see of it outside of the others, or the moved one would leave a ghost behind.
- Telling macOS the shape of the pointer takes up to 23 ms while many windows show something new, and it stops the main thread. So this does not happen while the user moves a window, and otherwise only every 0.1 s, unless the shape changes. With 13 windows on the screen, the moved one now follows at 118 steps a second. With 23 large ones it is about 70, because macOS puts all their shadows together again for each step.
- Everything else that happens to windows waits for the picture in the same way. A thread of its own hears of it, because macOS stops the main thread while a window is on its way into the Dock. Ordering a window to the front while it comes out of there would stop it for half a second as well.
- That only works if the list of windows is ahead of the picture. But Windows says that a window has another size only after its program has dealt with it, for some about 16 ms after it has happened. By then, everybody can see it. So after each click, the agent looks at the sizes of all windows every millisecond, for 0.4 s.
- Even so, the picture is sometimes first, by less than a millisecond: Windows stops the agent while it minimizes a window. For half a second after each click, the Mac therefore compares the top and bottom edges of the windows in each new picture with the last one. Both, because a picture can be half finished. If one has changed without a reason, all windows keep what they show until the agent has said why, for 24 ms at most. A window with such a change that nobody explains is left alone for a second, and twice as long after each further one, so that games do not suffer.
- Often there are two messages within a few milliseconds, such as one without a dialog, and one where its window is minimized as well. A window that leaves in the second one is not drawn any more after the first, because the picture may be that far already.
- The Mac shows how windows open, close, zoom and go into the Dock. Windows' own animations for that are off meanwhile, only for this session, and nothing about it is saved. A window that becomes maximized shows its old content until it is there, because programs draw the new one in pieces.
- A new window of Windows is transparent until its program has drawn something, about 0.3 s for Notepad. It appears on the Mac when a seventh of its area has changed, or after 0.4 s.
- Resizing waits for the program: Notepad draws 12 to 16 sizes a second, a console about 60. A window grows on the Mac when the picture has something else at its new edge, or after 150 ms. Some programs take 120 ms to fill the screen.
- Menus, tooltips and other popups are Mac windows too, without a shadow of our own, cut to the pixel.
- Windows puts the bar for the edges of the screen, which comes while the user moves a window, and the list of Alt+Tab into windows that are much larger and otherwise transparent (`XamlExplorerHostIslandWindow`). The guest's picture has the desktop there, so these stay out. Alt+Tab still works, but shows no list. The description for screen readers has the place of the list only the first time.
- The machine's own window comes back when the agent is gone, for the lock screen, and for questions that need an administrator.
- A covered window has no picture of its hidden part. Mission Control shows the gap.
- macOS puts a window in front of all others when it comes out of the Dock, after we have put it in its place. So the engine compares the real order with the guest's after each change and corrects it. Asking macOS for it can take 7 ms, so not while the user moves a window.
- Checked with 1,956 random steps in 25 minutes (open, move, activate, minimize, restore, maximize, close; up to about 10 windows): both sides had the same places and order after each one, half of the time within 0.24 s, always within 1.2 s.
- **Not done:** the hour of use that "Done when" asks for, programs that draw their own shadows (Chromium), full-screen programs, and grouping windows by launcher.

### Keyboard, pointer and programs

- The left Command key is Control in Windows, so that copying, pasting and undoing work as on the Mac. The right one stays the Windows key. Command-Q closes the program, Command-M and Command-H act on the window, and Shift-Command-Z becomes Control-Y. `--mac-shortcuts off` turns it off.
- The Mac draws the pointer, and the agent tells it which shape. Drawing it in the guest cost up to 587 jobs of the graphics card for one movement across the screen, and none now.
- `perp exec` runs a program as the user who is signed in, with input, output and exit code. What follows `cmd /c` reaches the command prompt as somebody typed it, because it has its own rules for quotation marks. `perp apps` lists programs from `shell:AppsFolder`, and `perp open` opens one and starts the machine if needed.
- `perp open` also takes files of the Mac, and the Finder has "Open with Perpendiculars" among its services. The engine turns the Mac's path into one on the network drive, and the agent into one with a drive letter. Without a program, Windows picks its own for the file. If "Mac files" is off, this ends with an explanation and does not share anything by itself.
- If the agent crashes, it writes down why and starts again. It asks Windows to end it last at shutdown, because any program can still stop the shutdown.

### 3D graphics

UTM's `viogpu3d` 0.6 is signed by Microsoft. It sends Direct3D 11 to virglrenderer on the Mac, where DXMT turns it into Metal, and Vulkan to MoltenVK. `perp-direct3d` stands in front of DXMT and corrects four things. Each looked like "parts of a window are missing until the pointer touches them":

1. **New shared pictures were cleared too late.** DXMT clears a new picture with the next work of the program that made it. Whatever another program had drawn into it by then was lost. We make the memory ourselves, which macOS hands out as zeros.
2. **No order between devices.** On a PC, one graphics card does everything in the order in which it was handed over. Here each device has a queue of its own, and the driver leaves it to chance which is first. Each shared picture now has a page of memory behind it that counts the work that draws into it, and a device waits for that before each use.
3. **"Immutable" things were used before they were filled.** The driver makes them without contents and fills them afterwards. DXMT takes "immutable" at its word and has nothing wait for the filling. Programs with XAML, like Paint, draw all icons with one white dot that was still empty then. Without a load on the graphics card, 1 of 8 starts of Paint had no icons, and with one up to 1 of 2. This can also hit parts of 3D models. We say "default" instead of "immutable" when there are no contents.
4. **Opened shared pictures were never freed,** because DXMT counts one reference too many. The desktop grew by about 80 MB with each start of Paint, to 3.5 GB. We give that reference back.

Other findings about the driver, which only a driver of our own could change:
- It waits for answers by yielding 256 times and then sleeping, which takes at least 1 ms in Windows. Giving its threads a higher priority, or keeping a core busy, did not pay off.
- Its own 120 Hz timer keeps an idle Windows at 10 to 17% of one efficiency core.
- `npt_d3d11_texture_set_desc` is missing, and the card does not come back after Windows restarts the device.

Direct3D 12 and OpenGL take longer ways, and end in the same MoltenVK:

```
Direct3D 12   driver ── render server ── vkd3d-proton ─────────────────────┐
OpenGL        mesadrv.dll ── Mesa's Zink ── driver ── render server ── perp-vulkan ─┴─ MoltenVK ── Metal
```

- **MoltenVK** is UTM's, with our patches. Metal has no geometry shaders, so we turn them into its mesh shaders. Mesa and vkd3d-proton also needed provoking vertices, triangle fans, wireframes and logic operations. Some of this uses Metal functions that Apple does not document.
- **vkd3d-proton** normally runs in Windows or Wine. Ours is a macOS library that the render server loads where it otherwise finds no Direct3D 12. It skips `perp-vulkan`, which hides something that it needs. The renderer does not tell Windows about Direct3D 12 by itself, so `perp-gpu` adds that to what the card says it can do.
- **An OpenGL driver for every program.** Windows loads the library that the registry names under `OpenGLDrivers\MSOGL`, for Arm and Intel programs from the same place. `mesadrv.dll` is an ARM64X library: Arm programs see one that passes everything on to `mesadrv-arm64.dll`, and Intel programs one for `mesadrv-x64.dll`. The Vulkan loader comes with Windows. The graphics driver has no Vulkan for programs with 32 bits.
- **OpenGL waited for Windows' clock.** The driver's short sleeps while it waits for the Mac took 16 ms each, and every picture that a program reads something from took two of them. `mesadrv.dll` asks for a finer clock, which Windows gives to that program only: 4 ms instead of 33 for a million triangles.
- **Bounds checks** of buffers in all shaders, which Mesa turns on if it can, make shaders that read much from buffers 40% slower, and change none of our 45 checks. `perp-vulkan` hides the feature.

### Launchers

- `perp set NAME --launchers on` makes them, off by default. 71 apps take 3 seconds and 40 MB.
- A launcher opens its program and ends. It does not own windows, so macOS shows all windows of a machine as one app. Launchers that own the windows of their program would fix that.
- Not done: files and links that are opened with a launcher. Offering every launcher for every file would fill the Finder's "Open With" menu, so this needs the file types of each program first.

### Speed and power

- **Processors.** Windows sees 10 equal cores. vCPUs run at a fixed high priority only while they are mostly idle, as described under Sound, and otherwise at the priority of an ordinary program that the user works with. A solver with 10 threads reaches 98 to 112 GFLOP/s in Windows.
- **Reaction.** From a key to the new picture: about 30 ms (median).
- **Disk.** Windows asks for each important write to be on the disk. `F_FULLFSYNC` takes 4 ms and `F_BARRIERFSYNC` 0.17 ms, so we use the barrier, which keeps the order, and a full sync at most one second later. Small safe writes went from about 200 to 1,280 a second. **The price:** if the Mac loses power, the last second may be missing, but nothing is in the wrong order.
- **Disk reads** that skip the queue were tried and dropped: not faster.
- **Mac files.** Windows may keep what it has read, with SMB leases, until the file changes on the Mac, which it learns within about 20 ms. That made reading small files twice as fast (392 to 422 files a second before, 764 to 981 after). Windows may not hold back writes, because then a Mac program would see an old file. Large files: 584 to 618 MB/s written, 622 to 923 MB/s read.
- **Network.** Reading the USB controller's rings in two halves made the network hang under load. One read now takes the whole entry. Frames have up to 9,000 bytes, and a full queue slows the sender down instead of dropping.
- **Sleep.** While a machine works, the Mac does not go to sleep by itself. While it is idle, it may.

### Clock, power button, TPM and snapshots

- **Clock.** After the Mac has slept, Windows' clock is late. The gateway's address answers time requests (NTP), and "Set up" has Windows ask every 64 seconds. The clock is right about a minute after a pause. Letting the agent set it needs an administrator. Moving the guest's counter ahead works too, but Windows then locks itself, as if nobody had been there for hours.
- **Power button.** Windows' default is "sleep", which here meant hibernation, and it could not wake from that: the memory image was refused and all open programs were lost. The agent sets the button to "shut down", and "Set up" turns hibernation off. "Fast startup" is a part of it: until then, Windows cannot use what it saved at shutdown, starts normally, and notes an unexpected shutdown (events 29, 41 and 6008). It stops trying after five failures. Leaving `_S4` out of the ACPI tables does not turn it off, with or without `_S5`.
- **TPM.** Windows asks through ACPI whether somebody is at the machine (`_DSM`). We answer that no question is waiting. This ended the TPM errors in Windows' log.
- **Snapshots** are clones of the disk, the firmware's variables and the TPM, taken while the machine is off (0.03 s, and 0.05 s to go back). A running machine would need the state of every device, including the graphics card's.
