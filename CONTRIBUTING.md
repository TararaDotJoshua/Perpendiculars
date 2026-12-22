# Contributing

Thank you for looking. Bug reports, tests on other Macs and code are all welcome.

## Reports

Say which Mac and which macOS you have, what you did, what you expected and what happened. `engine.log` in the machine's folder
(`~/Library/Application Support/Perpendiculars/vms/…`) often tells why. Read it before you attach it: it can contain names of files and programs.

## Code

1. [Build it](docs/building.md).
2. Before you send a change:
   ```sh
   cargo fmt --all
   cargo clippy --workspace --all-targets
   cargo test --workspace
   ```
3. Keep each pull request to one thing, and say how you tested it.

Some rules keep the project safe:

- **The guest is hostile.** Check every length, address and descriptor that comes from it. Add a test for what happens when it lies.
- **`unsafe` only in the crates that already have it,** and with a comment that says why it is sound.
- **What is saved to disk has a version.** A new version must be able to read the old one.
- **Do not send code or knowledge that is not yours to give.** That includes anything from disassembling or decompiling other
  virtualization products, and code whose licence does not fit the GPL 3.0.

What you contribute is published under the [GPL 3.0](LICENSE), like the rest.
