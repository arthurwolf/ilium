### Changed
- Worktree Git status is now refreshed when a worktree's Git metadata or top-level directory changes (commit, stage, checkout, fetch) instead of every 10 s; a 60 s fallback timer covers other edits, and panes whose directory watches cannot be registered keep the 10 s timer.
