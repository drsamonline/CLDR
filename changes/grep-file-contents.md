---
bump: minor
---

`/grep <text> [path]` searches what files *contain*, not what they are called: every hit is printed as `path:line: text`, binary and over-2 MB files are skipped and counted rather than dumped, and the search stops at the same depth and row caps as `/find`.
