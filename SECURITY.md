# Security

A virtual machine is a wall between a guest that may be malicious and your Mac. Holes in that wall matter most here: a guest that can
read or change what it was not given, or run code on the Mac.

**Please report them in private,** with "Report a vulnerability" on the
[Security page](https://github.com/TararaDotJoshua/Perpendiculars/security/advisories/new), and not as a public issue.

Only the newest version gets corrections. This is an early version that nobody outside the project has examined, so do not use it to
run malware on purpose.

Known, and by design:

- With "Mac files" on, every program in Windows can reach what you can reach on the Mac. It is off at first.
- The file of a machine's TPM holds the guest's secrets without encryption. FileVault protects it while the Mac is off.
