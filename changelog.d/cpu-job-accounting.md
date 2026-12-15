### Changed
- The pty worker supervisor now inspects only the registry entries that changed on each wake, keeping a slow full sweep as a safety net.

### Added
- Execution jobs are accounted per kind (count and thread CPU time) through `ilium_execution::job_cpu_snapshot`.
