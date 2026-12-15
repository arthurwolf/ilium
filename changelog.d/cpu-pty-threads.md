### Changed
- Each terminal pane now uses three OS threads instead of five (four instead of six on Windows): child-process reaping and queued-input deadlines run on two shared background threads for all panes, which lowers memory use and scheduler load with many panes open.
- The server no longer polls each pane's child process for exit (about two `wait4` calls per second per pane): it reads the exit recorded by the shared reaper, which is woken by the child's process handle.
