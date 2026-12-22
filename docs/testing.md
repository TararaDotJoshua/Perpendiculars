# Testing

```sh
cargo test --workspace
```

The tests need no entitlement and no guest: they run the real daemon with a fake engine.
`crates/perp-hv/examples/holes.rs` checks shared memory with a tiny guest, and says how to run it.

GitHub runs them for each change, without those that need the graphics card and without `a_thread_can_hurry_and_stop_it`, which
asks macOS for a high priority and does not get it there. The same happens on any Mac with `taskpolicy -c utility`. Run that
test on your own Mac when you change `perp-hv`.

Some tests in `perp-direct3d` and `perp-gpu` use the real graphics card when `target/graphics` is there.

## Whole guests

For tests, `PERP_REMOTE=FOLDER` makes the daemon's machines listen in that folder for commands, one per line:

| Commands | |
|---|---|
| `screenshot FILE`, `pointer FILE` | Save the screen, or the shape of the pointer |
| `type TEXT`, `key control+c`, `mac-key windows+c` | Use the keyboard. `mac-key` acts as the Mac's keyboard does, with `windows` for Command |
| `move X Y`, `click X Y`, `double-click X Y`, `right-click X Y`, `drag X1 Y1 X2 Y2` | Use the pointer |
| `resize W H [DENSITY]` | Change the size of the screen |
| `windows`, `windows off`, `window ID ORDER`, `apart`, `apart off` | Write the list of windows to `engine.log` whenever it changes, act on one (such as `window 7 close`), and separate them or not |
| `focus`, `focus off` | Act as if the machine's window were active or not, for the clipboard |
| `record FILE`, `record` | Write the sound to a file, until the next `record` |
| `report`, `reaction KEY` | Write to the machine's `engine.log` where its processors are and how long the graphics card takes, or how fast the screen answers to a key |
| `patience MICROSECONDS` | How long the graphics card waits for more work before it sleeps |
| `pause`, `resume`, `power-button`, `reset`, `off` | |

## Linux without firmware

A Linux kernel can also start directly. It must be an uncompressed arm64 `Image`:

```sh
target/release/perp-vm-hv linux --kernel Image --initrd initrd --disk disk.raw \
    --arguments "console=ttyAMA0 root=/dev/nvme0n1p1"
```

The guest's serial port is the terminal.

## Speed

`bench/run.sh` compares a small Linux guest with the Mac itself, in about half a minute. See [performance](performance.md).
