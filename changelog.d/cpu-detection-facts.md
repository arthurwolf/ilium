### Fixed
- An agent started by a pane shell is no longer missed on Linux when its process was first read between fork and exec; young processes get their command line re-read once.

### Changed
- Detection evidence that only differs in the quoted live status row is now sent to clients at most every 2 seconds per pane, cutting idle IPC traffic.
