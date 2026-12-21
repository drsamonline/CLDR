---
bump: minor
---

A new `/hash <file>` prints a file's SHA-256 — the short prefix first, the full 64 characters under it — and refuses a file over 512 MiB instead of hashing part of it and calling that the file's digest.
