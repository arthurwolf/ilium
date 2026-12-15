### Changed

- The Codex goal reader no longer spawns a bubblewrap/python sandbox for every refresh: when `goals_1.sqlite` and its `-wal` (device, inode, length, nanosecond mtime) are unchanged since the last successful read of a thread, the cached goal is reused. Thread-binding proofs around every read are unchanged, and any metadata error falls back to a real sandboxed read.
- The goal store resolves the home directory once instead of on every tick.
