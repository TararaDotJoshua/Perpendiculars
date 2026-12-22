# Performance

All of this was measured on 21 and 22 December 2026 on one MacBook Pro with M1 Pro (8 fast and 2 slow cores, 32 GB) and macOS 27.3.
Other Macs will give other numbers. If you measure yours, please share it.

## The engine against the Mac

`bench/run.sh` runs the same Rust program on the Mac and in a small Linux guest of Engine B with all ten cores and 4 GB, and
takes the middle one of three rounds. Another virtual machine was idle on the Mac at the same time.

| | Mac | Guest | |
|---|---|---|---|
| Processor, one core | 46.3 units/s | 43.6 units/s | 94% |
| Processor, ten cores | 345.9 units/s | 328.1 units/s | 95% |
| Copying memory | 44.4 GB/s | 35.2 GB/s | 79% |
| From starting the engine to the guest's first program | | 0.31 s | |

A unit is the multiplication of two matrices of 400 × 400 and a search for all primes below 300,000.

**Disk.** The guest wrote 4.9 GB/s and read 6.7 GB/s one after the other, and did 45,000 reads of 4 KB a second in no order. These are
*not* the speed of the SSD: the Mac keeps what the guest uses in memory. The Mac's own numbers without that help were 5.2 GB/s,
2.7 GB/s and 14,700 reads, so the two cannot be compared.

## Windows

Windows 11 Pro (26H2) with the tools from its disc.

| | | How |
|---|---|---|
| From "start" to the lock screen | 6.9 to 9.2 s in six starts, and 12 s in the very first one | 6 cores and 8 GB, on copies of an installed Windows, with pictures of the screen several times a second |
| Direct3D 11, in step with the screen | 120 pictures a second | A test program of ours, on a 120 Hz screen |
| Direct3D 11, without waiting | 520 to 545 pictures a second | The same |
| Direct3D 11, objects drawn | 4.4 to 4.7 million a second | The same, with small objects and no changes in between |
| Direct3D 11, with new values for each object | 0.9 to 1.1 million a second | The same |
| Direct3D 11, sending data to the graphics card | 3.0 to 3.3 GB/s | The same |
| OpenGL, a surface of a million triangles | 4.0 ms a picture | Another test program of ours, 1600 × 1000 pixels. It reads a pixel of each picture, to be sure that it is done. Arm and Intel programs are equally fast |
| OpenGL, 128 lights out of a buffer for each pixel | 6.5 to 7.6 ms a picture | The same |
| OpenGL, 3,000 small objects with a colour of their own | 6.5 to 7.0 ms a picture, and 7.6 to 8.1 ms in an Intel program | The same |
| Key press to new picture in Notepad | 13 to 32 ms | Medians of 20 key presses, on two versions during development |
| The same next to a heavy 3D program | 27 to 49 ms | A few key presses took longer than 0.4 s |
| Small writes that must be safe | 1,280 a second | About 200 before the change that [the architecture](architecture.md) describes |
| Reading large files of the Mac on drive M: | 622 to 923 MB/s | |
| Taking a snapshot, and going back | 0.03 s and 0.05 s | A machine that is off, with a disk of 64 GB |
| Making launchers for 71 programs | 3 s | |

With separate windows, moving one very fast (up to 6,200 pixels a second, from side to side), measured on the Mac's
screen at 120 Hz:

| | Until 22 December | Now |
|---|---|---|
| Pictures where the window's content was at another place than its frame | 31% | None |
| How far the window is from a smooth way, half of the time and at most for 95% of it | 11 and 45 pixels | 2 and 7 pixels |
| How far it is behind the hand | | 20 ms |

The start-up time and the first table come from separate runs for this page. The rest was measured while the program was being
written, with test programs that are not in this repository.

## What is missing

No game, CAD program or known benchmark such as Geekbench has been measured yet, and nothing has been compared with other
virtualization products. Battery life has not been measured either: an idle Windows keeps one slow core 10 to 17% busy.
