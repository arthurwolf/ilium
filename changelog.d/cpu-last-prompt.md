### Changed
- The last-prompt banner history no longer re-reads whole transcripts. A Codex rollout is now read once from its end (only as far back as the newest 100 prompts), then only the lines appended since; an unchanged file is skipped after a single `stat`, and a replaced or truncated file restarts cleanly. Before, every Codex pane re-parsed its entire rollout every 15 seconds on a new thread (hundreds of megabytes per read on long sessions).
- Last-prompt transcript reads now run on the shared I/O bank instead of a new thread per read, and only for panes that are displayed; a pane that becomes displayed is read at once.
- The Claude goal reader skips its identity checks and read while the transcript is unchanged, and checks hidden panes every 30 seconds instead of every 3 (displayed panes keep 3 seconds).
- The home directory is resolved once instead of on every tick.
