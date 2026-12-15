### Added
- Resource actions that are refused can now be forced by the user: "Force anyway" (Ctrl+F) in the control panel dialog, or `--force` on `ilium resource release|cancel|unlink|archive|gate|rebind|recover`.
- A refusal caused by a still-running workload now names its processes and the command that stops them.

### Fixed
- A legacy `register-custody` record no longer blocks a resource for ever: a machine reboot now counts as proof that its workload ended.
- A resource request the server never answers no longer leaves its dialog waiting for ever: a forced action gives up after 10 seconds (the command line too) with a note to restart Ilium when the server is older, and other requests after 60 seconds with a retry hint.
