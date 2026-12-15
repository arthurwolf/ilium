### Changed

- Codex goal reads use one long-lived sandboxed query worker per Codex home, kept while Codex panes exist, instead of starting a new bubblewrap/python sandbox for every query. The worker is restarted when it exits, times out or its database files change, and is stopped when no Codex pane remains. The sandbox policy, read-only database access and thread-binding proofs are unchanged.
- Goal sandboxes are launched without forking the whole client process (vfork-style launch with the same resource limits, `no_new_privs` and descriptor fencing).
- The goal store no longer rebuilds its per-pane context map on every tick when no Codex pane identity changed.
