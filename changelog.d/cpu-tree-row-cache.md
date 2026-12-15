### Changed
- The sidebar reuses each drawn pane row's composed label between frames and redraws only its status slot on spinner and animation frames, so working agents cost less CPU per frame. Any change to a row's title, status, progress, settings or other inputs recomposes that row.
