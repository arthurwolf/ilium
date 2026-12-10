### Added

- `ilium resource run <reservation-id> -- <command>` supervises a hardware workload and its descendants in a systemd user scope, and clears its custody once all have stopped, handing a stale reservation to the next waiter.
- `ilium resource recover ... --physically-cleared` lets the user clear a stale legacy custody record after inspecting the hardware; it is audited and kept distinct from verified termination.
- `ilium resource status` and the resource panel explain occupancy, owner liveness, missing stop proof and the available action.

### Changed

- New `register-custody` records are refused; migrate launchers to `resource run`. Older running servers refuse the shared resource ledger once the new records exist.
- Revoking, confirming and operator clearance are refused when the requesting process belongs to a coding agent.

### Fixed

- A reservation left stuck by an exited owner with a custody record can now be recovered.
- `ilium resource create --name` and `edit --name` no longer treat the resource title as an external participant name and refuse the request.
