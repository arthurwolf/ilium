### Changed

- Each pane's child reaper now sleeps on a Linux pidfd instead of polling the child once a second, removing one wakeup per pane per second and noticing a child's exit immediately. Other platforms, and kernels without pidfd support, keep the polling reaper.
