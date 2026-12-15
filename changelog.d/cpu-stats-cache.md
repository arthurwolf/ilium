### Changed
- The session-statistics restart cache is no longer rewritten when nothing changed. Before, every save rewrote the 300 KB cache file with an fsync even when the transcript offsets were identical to the saved ones. Now a save returns early when the main and sub-agent offsets and file fingerprints match the saved entry, which cuts idle disk writes and CPU.
