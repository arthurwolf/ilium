### Changed
- The process-wide worker join supervisor (`ilium-pty-joins`) and idle execution-pool workers no longer wake on a fixed timer (every 10 ms and every 25 ms respectively); they sleep until a worker exits, is cancelled, or a job or shutdown arrives, removing roughly a hundred wake-ups per second from every Ilium process.
