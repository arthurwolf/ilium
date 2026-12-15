### Changed
- The client's shared background-work memory allowance rose from 528 MiB to 4 GiB.

### Fixed
- Pressing Enter by hand in a Claude or Codex pane could freeze the whole client, with every pane showing "waiting for initial terminal state". If the transcript check that precedes the Enter was refused memory, the Enter and everything typed after it was held for ever. A held Enter is now forwarded after at most 2 seconds.
