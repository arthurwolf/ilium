For local background commands on aquarelle, apply the scheduling policy in `~/.claude/CLAUDE.md` using `background-run`; existing nice/ionice examples below also require that policy. Remote worker allocation remains separate.

# Ilium performance audit

This document is the reproducible performance ledger for the client/server
runtime. It records the observed production problem, controlled workloads,
every accepted optimization, its isolated result, and the final installed
runtime result. Values are interval averages or multi-sample medians; an
instantaneous process sample is never used as evidence.

## Fresh terminal startup qualification

Fresh creation is measured separately from selecting an existing pane. Build matching release `ilium` and `ilium-server` binaries, then run `cargo test --release -p ilium --test pty_tui_smoke terminal_pool_runtime::fresh_terminal_startup_with_128_idle_and_busy_panes -- --ignored --nocapture` through ni-build in an isolated build folder. The existing 128-pane selection-recovery test and its five-second gate remain independent.

The fresh-start harness uses 127 existing synthetic PTYs plus one newly created terminal, 32 trials each with idle and continuously busy background terminals. A real keyboard creation action starts the clock; a unique marker must appear inside the content viewport. Reports include successful p50/p95/p99/max and separately counted failures and censored trials. The two-second per-trial limit is an acceptance target, not a measured result.

With isolated file logging enabled and `RUST_LOG=ilium_startup=debug`, numeric startup records cover creation intent/admission, server request receipt, process launch, first raw PTY read, first parsed publication and successful frame emission. A frame retains the terminal identities and output sequences captured during composition; rejected or uncertain output is excluded. These records contain no command or terminal text. Same-process intervals use monotonic clocks; cross-process intervals use wall clocks and require a stable host clock. Synthetic fixture performance does not establish the duration or cause of a user's real agent startup incident. Add parser workers only after these measurements identify parsing as the bottleneck.

## Environment and protocol

- Host: `aquarelle`, Linux 7.0.0-29-generic, Intel Core i5-11600K, 6 cores / 12
  logical CPUs.
- Scheduling: every build, test, benchmark, and controlled Ilium process runs
  under `nice -n 19 ionice -c 3`.
- Process CPU: `pidstat -u -w`, one-second intervals, at least 20 intervals.
- Animation acceptance records input-to-visible-marker latency on isolated real
  PTYs, animation `completed_frame_age_us` and terminal `frame_age_us` from
  successful client presentation traces, and matched client/server CPU plus
  peak RSS. Cached and live playback
  use the same scene, terminal geometry, fixture input and warm-up; the large
  document case uses the same immutable document corpus on both builds. Report
  latency and frame-age distributions (p50/p95), not only means. No before/after
  result for the worker-architecture change is accepted until both release
  binaries are bound to source hashes and run through this protocol.
- Current-source qualification note (2026-10-07): the owner of release benchmark
  monitor 82 reported at 19:09 that `ilium-client/src/filesystem/tests.rs` and
  `ilium-client/src/editor_input_backlog.rs` changed after the run began. The
  monitor's final source manifest and terminal receipt must determine whether
  the run is usable; do not accept its measurements without that readback.
- Instrumentation readiness (2026-10-08): the client now emits successful-frame
  trace fields for animation request-to-emission, completed-frame age, prepared
  frame age and output duration (`ilium-client/src/lib.rs`). These are per-frame
  trace events, not yet a source-hash-bound harness reporting distributions or
  associating a marked input with its successful visible presentation. Capture
  requires `[debug].file_logging_enabled = true` and `RUST_LOG=ilium_client=trace`
  in the isolated run; file logging defaults off, so measurements cannot assume
  these events are present. Use synthetic fixture data because the same logger
  can retain provider request/response text. The
  `animation_pipeline_probe` now summarizes worker request-to-collection p50/p95
  after its cold sample, while retaining per-frame samples. It still uses a
  memory writer rather than a real PTY; current
  PTY responsiveness tests do not report input-to-visible p50/p95, and the
  40 MiB PTY case measures input custody rather than a large editor document.
  There is also no paired client/server peak-RSS and CPU run for the requested
  cached-animation, live-animation and large-document workloads. The trace
  fields improve instrumentation readiness but do not establish those results.
- Microbenchmarks: optimized Rust test build, one warm-up, seven fixed-size
  samples, median reported in nanoseconds per operation.
- TUI process workload: isolated XDG state and runtime directories under
  `/ram`, installed binaries, a controlled tmux server, and real PTYs running
  the cross-platform `ilium-fixture-agent` copied as a Codex-named process.
- Main many-pane shape: 49 working Codex panes. Large-surface measurements use
  266 columns by 68 rows and select a real pane through Ilium's normal tree
  interaction.

The machine was busy during the live observation (12 logical CPUs, load around
11-15). Controlled comparisons therefore use repeated distributions and the
same workload on both sides of each change. Absolute CPU values remain useful
for scale; paired changes are the optimization evidence.

## Baseline

### Running installed session

The observed installed session had 49 panes and a 266x68 terminal. Its client
used 96.75% CPU over 20 seconds (94.20% user, 2.55% system); its UI/main thread
accounted for 93.95%. The detached server used 42.18% CPU (16.49% user, 25.69%
system). The client received no bytes over a ten-second counter interval while
remaining busy, proving that its immediate cost was timer-driven work rather
than incoming terminal output. The server read about 134.8 MB and wrote about
193.8 MB in the same interval.

The server snapshot was about 49.8 MB. Almost all of it was persisted agent
diagnostics rather than the tree or pane restart metadata. The client held
roughly 678 MB RSS and the server roughly 546 MB RSS.

### Controlled installed-binary workloads

| Workload | Client CPU | Server CPU | Notes |
|---|---:|---:|---|
| Empty session, 80x24 | 0.03% | 0.00% | 30-second interval |
| 49 working panes, 80x24, no selected pane | 4.20% | 17.33% | 30-second interval |
| 49 working panes, 266x68, selected pane | 11.98% | 17.27% | 20-second interval; client 11.43% user, server 12.78% system |

The many-pane server alternates near-idle seconds with 20-40% bursts on its
detection deadlines. `/proc` counters show tens of megabytes read per interval
even though every fixture process is stable. This matches the whole-host
`sysinfo` refresh in the detection loop. Idle PTY reader threads also wake five
times per second each because Unix cancellation is implemented with a 200 ms
poll timeout.

### Baseline microbenchmarks

| Boundary | Median | Seven samples (ns/op) |
|---|---:|---|
| Full client draw, 49 working panes, 266x68 | 862,190 ns | 818,214; 820,632; 860,622; 862,190; 922,695; 1,111,998; 1,293,693 |
| Apply known-agent terminal output | 484 ns | 476; 481; 483; 484; 488; 551; 755 |
| Apply plain-shell terminal output | 250,544 ns | 230,097; 247,378; 250,172; 250,544; 250,804; 254,588; 260,763 |
| Reconcile a project with no chatroom | 901 ns | 832; 842; 889; 901; 945; 966; 967 |

The plain-shell path is about 500 times more expensive than the known-agent
path because it hashes every visible cell after each accepted output frame.

## Audit coverage

Every production Rust module was inspected, including all 17 workspace crates,
the patched `vendor/vt100` parser, and the vendored `tui-tree-widget`. The audit
followed ownership boundaries rather than scattering local patches:

- pure domain and schemas: `ilium-core`, `ilium-agent-debug`, `ilium-ipc`;
- process/session classification: `ilium-detect`, `ilium-agent-session`;
- PTY, OS, and transport adapters: `ilium-pty`, `ilium-platform`,
  `ilium-transport`;
- detached runtime: `ilium-server`;
- render cache, event loop, and presentation: `ilium-client` and its tree
  widget;
- persistence and entrypoints: `ilium`, server persistence, client workspace
  storage;
- auxiliary boundaries: logging, inference, Kilo Gateway, sound, and voice.

Test-only fixtures were checked for benchmark suitability but are not runtime
optimization targets. Network inference, sound discovery, editor parsing, and
filesystem pickers are user-triggered rather than persistent hot loops; their
work remains outside the first optimization set unless a focused benchmark
shows a regression.

## Accepted optimization ledger

Each item is applied and measured separately. `Pending` means the audit has
accepted the mechanism but the implementation/result has not yet landed.

| ID | Ownership and mechanism | Primary measurement | Risk | Status/result |
|---|---|---|---|---|
| P01 | Client clock: sleep to each exact visible animation boundary (90 ms working spinner, 220 ms background clock, 450 ms done pulse, 175 ms creation pulse) instead of polling every 50 ms. | Many-pane process CPU and terminal write count | Low; animation phase tests | Implemented. Selected 49-pane client: 11.98% -> 11.03% CPU (-7.9%); terminal writes 117.2/s -> 82.8/s (-29.3%). |
| P02 | Client clock: compute animation requirements in one pane traversal and reuse them for tick/redraw scheduling. | Scheduler microbenchmark | Low; state coverage | Implemented. 49-pane scheduler median 400 ns -> 349 ns (-12.8%). |
| P03 | Client loop: represent the recorded surface as a borrowed/copyable key instead of allocating a `String` every turn. | Event-loop microbenchmark | Low | Implemented. Unchanged-surface median 11 ns -> 3 ns (-72.7%); owned formatting now occurs only on an actual transition. |
| P04 | Chatroom adapter: reconcile integrations on an explicit one-second deadline and immediately after structural snapshots, not every animation frame. | Chatroom-present and absent microbenchmarks | Medium; external file changes | Implemented. Existing-room skipped turn 24,043 ns -> 1 ns (>99.99%); no-room 901 ns -> below 1 ns. Filesystem work is capped at 1 Hz. |
| P05 | Client damage tracking: hidden-pane `ScreenUpdate`s update their cache without forcing a full frame. | Hidden-output boundary benchmark and many-pane process workload | Medium; visibility transitions | Implemented. Hidden known-agent batch 862,674 ns estimated baseline (484 ns output + 862,190 ns draw) -> 237 ns (-99.97%, 862.4 us avoided per hidden-only batch). Cumulative selected 49-pane CPU after P02-P05: 11.03% -> 10.40% (-5.7%). |
| P06 | Client terminal renderer: cache converted terminal cells by visible-screen revision and geometry, so sidebar-only animation does not reinterpret the vt100 grid. | Full-draw microbenchmark | Medium; stale-cell prevention | Implemented. Selected 49-pane full draw median 788,601 ns -> 449,403 ns (-43.0%). Output, replay, resize, history movement, and geometry invalidate; frozen history ignores hidden live changes. |
| P07 | Tree renderer: cache the semantic `TreeItem` hierarchy by tree/order/settings revision and refresh only animation-dependent row spans. | Tree/full-draw microbenchmark | Medium | Implemented as a per-row label cache, unmeasured (2026-12-14). `tree_row_cache.rs` keeps each drawn pane row's four-span label (identity, long-term slot, right-now slot, title) and reuses it when its inputs are equal by value, not by revision: title text for the current width, inferred icon, bookmark, status, progress, queue length, scheduled countdown in whole seconds, custom label, resource wait, frozen, editor filename, agent model, unread and viewed state, terminal-activity phase, Done-pulse parity, title-inference frame and freshness warning, plus frame-wide icons and presentation settings (a change empties the cache). The right-now slot is recomputed every frame (custom rules are still evaluated) and patched in; a fresh label whose slot differs from that helper is not cached. Row layout, density, flash and branch line still run every frame, as does the tree skeleton and ordering (no tree revision reaches `render`). Rows not drawn are evicted. Gain is bounded by drawn-row label composition, a small share of the ~500 us drawn-row cost (P09: composing 93 extra labels cost ~46 us). Benchmarks: `benchmark_tree_render_153_panes_row_cache` (tree panel) and `benchmark_tree_row_cache_animation_frames_with_153_working_panes` (full UI), both advancing the clock one spinner frame per draw. |
| P08 | Vendored tree widget: expose and reuse the identifier order from its render flatten instead of recursively cloning every path again in Ilium. | Isolated 49-row flatten benchmark | Low | Implemented. Removed second flatten 2,271 ns -> below 1 ns (>99.9%); full-draw impact is below run-to-run noise. |
| P09 | Tree renderer: cache presentation ordering and visible row metadata until tree/open/order state changes. | Tree/full-draw microbenchmark | Medium | Implemented as stateless window composition (2026-12-13), nothing cached between frames. Pane rows outside the drawn window become blank placeholders of their exact height, predicted by the widget's own fitting policy (`TreeState::next_render_window`). An equivalence test and a debug assertion check that the composed frame is unchanged. 153 working panes, in-binary A/B: tree panel 830 -> 784 us (fastest samples), full draw on a selection change 1,819 -> 1,780 us median (-2%). Animation-only medians were noisy because the three ignored benchmarks ran concurrently. |
| P10 | Plain terminal tracking: replace SipHash cell hashing with a dimension- and cell-delimited FNV-1a text fingerprint. | Plain-terminal output benchmark | Low; visible-change tests | Implemented. Median 250,544 ns -> 195,507 ns (-22.0%). UTF-8-impossible 0xff delimiters preserve cell boundaries; style/cursor-only changes remain ignored. |
| P11 | Client history: retain a logical start offset and compact geometrically instead of moving the complete bounded history on every over-budget append. | Full-history append benchmark | Medium; byte offsets | Implemented. 1 KiB append at a full 1 MiB cap 24,053 ns -> 175 ns (-99.3%, amortized). Exact retained-tail and compaction regression test added. |
| P12 | Client search history: use immutable shared segments so an active search makes the next output append rotate to an empty segment instead of cloning retained history. | Concurrent-search append benchmark | Medium | Implemented. First 1 KiB append with a live 1 MiB snapshot 86,339 ns -> 263 ns (-99.7%). Search concatenation moved to the background worker; snapshot stability is tested. |
| P13 | OSC-8 parser: consume through a cursor and compact geometrically instead of repeated front drains while parsing fragmented links. | Fragmented-link benchmark | Medium | Rejected after measurement and reverted. The normal fragmented-link path regressed 1,758 ns -> 2,205 ns (+25.4%); this candidate does not count as an optimization. |
| P14 | IPC codec: submit the length header and payload with one vectored write and eliminate the unconditional flush. | Framing benchmark and protocol tests | Low | Implemented. Typical frame transport calls 2 writes + 1 flush -> 1 vectored write + 0 flushes; encoder median 17 ns -> 14 ns (-17.6%). Partial vectored writes retain exact framing. |
| P15 | IPC codec: retain read scratch capacity per connection instead of allocating a new payload vector for every frame. | Framing throughput benchmark | Medium; API lifecycle | Implemented. Repeated 264-byte frame decode median-equivalent 67 ns -> 63 ns (-6.0%); long-lived client and server readers now own the reusable buffer. |
| P16 | Server activity: debounce output-derived node activity revisions per pane/burst rather than taking the tree write lock and broadcasting on every first raw chunk. | Activity mutation benchmark | Medium; unread/activity semantics | Implemented. A 10,000-chunk burst 151,268 ns -> 6,794 ns (-95.5%) in the mutation gate benchmark, with one revision/broadcast in the 50 ms window; first and periodic activity remain observable. |
| P17 | Server output: add a bounded sub-frame coalescing window so adjacent PTY reads become one IPC event without affecting interactive latency. | Async burst benchmark | Medium | Implemented. A scheduler-adjacent 32-chunk/2 KiB burst now becomes one frame instead of 32 (-96.9%) in 32,112 ns; the single follow-up window is capped at 750 us and merged payloads remain capped at 16 KiB/32 chunks. |
| P18 | PTY journal: share immutable chunk bytes between the replay journal and live broadcast instead of cloning every read. | Journal append benchmark | Low | Pending |
| P19 | Unix PTY cancellation: poll the PTY and an explicit cancellation fd indefinitely instead of waking every reader every 200 ms. | 49-idle-pane context switches/CPU | Medium; OS adapter | Pending |
| P20 | Detection architecture: cache process identity by refreshed process-table generation, separately from screen activity. | Identity-cache benchmark | High; process replacement | Implemented. A cache hit costs 19 ns and reduces a cached 49-pane pass from 49 process-tree walks to zero. Every whole-host refresh increments the generation, so replacements invalidate all conclusions atomically; opt-in diagnostics always sample live. |
| P21 | Detection scheduler: coalesce nearby identity deadlines behind a minimum global refresh interval while preserving one refresh for a due batch. | Refresh-gate benchmark | Medium | Implemented. Synthetic 1 ms-spaced due batches perform 40 whole-host refreshes instead of 10,000 (-99.6%); decisions cost 100,372 ns total. Process identity may be at most 250 ms stale. Opt-in diagnostics bypass coalescing so their evidence remains freshly sampled. |
| P22 | Detection classifier: when identity, goal-owner input, request generation, and screen generation are unchanged, reuse the complete screen classification without rebuilding text or rescanning signatures. | Unchanged-screen classifier benchmark | Medium | Implemented. Representative 60-row agent screen 32,317 ns -> 26 ns (-99.92%). Forced checks and opt-in diagnostics bypass the cache. |
| P23 | Detection indexes: retain the process-child index for the lifetime of its refreshed `System` snapshot and reuse it for cheap activity passes. | Detection index benchmark | Low | Implemented. Rebuilding the live-host child index costs 292,131 ns; reuse costs 2 ns (>99.99% lower) on cached-system passes. The index is rebuilt exactly with each `System` refresh. |
| P24 | Snapshot writer: separate/bound durable diagnostic history from the small crash-recovery tree so unrelated mutations do not repeatedly serialize tens of megabytes. | 50 MB snapshot benchmark and RSS | High; recovery/migration | Pending |
| P25 | Snapshot writer: serialize the machine-owned atomic snapshot compactly. | Snapshot serialization benchmark | Low | Implemented. Representative debug-bearing snapshot serialization 752,741 ns -> 406,087 ns (-46.1%); bytes 641,512 -> 355,927 (-44.5%). Load remains format-compatible JSON. |
| P26 | Logging adapter: buffer file writes and flush on boundaries instead of locking and issuing a file write per diagnostic event. | Logging throughput/syscalls | Medium; crash-tail durability | Rejected and reverted. Cross-event buffering made newly emitted diagnostics invisible to concurrent readers until disable/buffer fill, violating the live Debug-log contract; baseline event append is 427 ns. |
| P27 | Voice audio: replace per-sample `VecDeque` playback churn with contiguous bounded blocks/ring indices in the realtime callback. | Audio queue benchmark | Medium; realtime correctness | Rejected after measurement and reverted. Draining 48,000 samples regressed 41,141 ns -> 93,417 ns (+127.1%); `VecDeque` remains the faster measured queue. |
| P28 | Snapshot capture: release tree and pane read locks before awaiting/cloning the independent diagnostic journal. | Lock-hold benchmark | Low | Implemented. A full 5,000-entry diagnostic clone measured 1,171,193 ns; that entire interval is now removed from the tree/pane lock hold. |
| P29 | Empty-client scheduler: leave chatroom reconciliation unarmed until the first authoritative tree snapshot instead of scheduling a pointless immediate filesystem pass. | Scheduler regression tests | Low | Implemented. Initial maintenance delay 0 ns -> 1 s idle sleep; structural snapshots still arm immediate reconciliation, after which P04's 1 Hz deadline applies. |

## Aggregate result

Twenty-one of the 29 audited candidates were implemented and retained. Three
measured regressions or contract violations were reverted, and five larger
follow-ups remain deliberately pending. The retained set therefore exceeds the
requested 20 individually implemented optimizations without counting rejected
experiments.

The final release was built with the low-priority policy and installed to both
runtime search locations. Live `/proc/<pid>/exe` links resolved to
`/home/arthur/.local/bin/ilium` and
`/home/arthur/.local/bin/ilium-server`; their SHA-256 hashes exactly matched
the corresponding `target/release` artifacts. A fresh isolated tmux client
then contained 49 working Codex fixture panes, selected a real pane, and
rendered its live PTY status and terminal stream at 266x68.

| Matched 49-pane workload | Baseline | Final installed release | Change |
|---|---:|---:|---:|
| Client CPU | 11.98% | 6.64% | -44.6% |
| Server CPU | 17.27% | 7.62% | -55.9% |
| Combined CPU | 29.25% | 14.26% | -51.2% |
| Client write syscalls | 117.2/s | 99.3/s | -15.3% |

The aggregate values are Linux process CPU percentages calculated from
two 20.02-second `/proc/<pid>/stat` counter intervals after warm-up, not
instantaneous `ps` samples. The table reports the two-sample median; individual
combined samples were 14.64% and 13.89% CPU (client 6.79%/6.49%, server
7.84%/7.39%). Final client and server RSS were 56,260 KiB and 28,344 KiB in the
controlled fixture.

The process-level result is intentionally reported only for the complete
retained set: several optimizations share the same scheduler, rendering, and
detection work, so assigning the aggregate CPU delta additively to individual
changes would double-count avoided work. Each row above instead has its own
focused before/after boundary measurement, while P01 and P05 also carry
intermediate matched-process measurements.

`perf` call-stack sampling was unavailable because the host has
`perf_event_paranoid=4`, and attaching a profiler to the existing processes
was denied. Attribution therefore combines interval process/thread counters,
I/O counters, source tracing, and focused optimized microbenchmarks. The host
was concurrently busy, so exact percentages will vary with load; the matched
workload, fixed terminal geometry, low scheduling priority, and counter
interval make the direction and scale reproducible without disturbing the
user's normal session.

## Second optimization pass

The already-completed 21-optimization release was first rebuilt from a clean
release tree and deployed as the requested checkpoint. Its installed hashes
were `599c1a99c1c33a9307911af84465881fa7381f06817db94cbbc9aea4efd86575`
(`ilium`) and
`864810cd8dc8c149830b69aafdbb9af83a533f1dbb4f4739e5549cb6898da47e`
(`ilium-server`). Both hashes were confirmed through live `/proc/<pid>/exe`
paths before the follow-up work began.

The second pass retained ten further changes. Each one removes allocation,
copying, scanning, or periodic wakeups at an existing architectural boundary;
none relaxes rendering, ordering, detection, or teardown semantics.

| ID | Ownership and mechanism | Focused before | Focused after | Change |
|---|---|---:|---:|---:|
| P30 | Client tree ordering returns a borrowed `Cow<[NodeId]>` when manual/split order already is the authoritative child slice. | 44 ns | 25 ns | -43.2% |
| P31 | Visible tree IDs traverse opened domain nodes directly instead of constructing presentation labels, widget items, and filesystem virtual rows. | 123,655 ns | 1,865 ns | -98.5% |
| P32 | Sidebar density uses its two static indentation strings instead of allocating with `repeat` on every row. | 94 ns | 32 ns | -66.0% |
| P33 | Tree-item construction reuses one mutable identifier path across siblings instead of cloning the parent path for every child. | 3,982 ns | 147 ns | -96.3% |
| P34 | Vendored tree flattening writes into one recursive accumulator instead of building and appending a temporary vector per subtree. | 7,007 ns | 4,603 ns | -34.3% with P35 on the real flatten boundary |
| P35 | Each opened subtree reserves its immediate item count in the flatten accumulator, avoiding geometric growth on wide groups. | 414 ns | 217 ns | -47.6% |
| P36 | The widget stores visible-row `(row, flat-index)` pairs and resolves paths from the existing flattened identifier vector instead of cloning every visible identifier path. | 1,860 ns | 31 ns | -98.3% |
| P37 | Detection snapshot selection iterates already-identified due panes and looks them up directly, removing an intermediate set and full registry scan. | 2,121 ns | 643 ns | -69.7% |
| P38 | Detection's due-pane collection preallocates from the known pane count. | 177 ns | 56 ns | -68.4% |
| P39 | Unix PTY readers block on the PTY plus an explicit platform-owned wake pipe instead of polling cancellation every 200 ms. | 238.9 voluntary context switches/s | 3.4/s | -98.6% |

The full 49-pane client draw boundary improved from a fresh paired median of
2,018,526 ns to 1,702,611 ns (-15.6%). That aggregate includes P30-P36 and is
reported separately from their synthetic boundaries because the complete draw
also contains terminal conversion, layout, and styling work that those changes
do not affect.

P39 was additionally measured through the installed detached server with 49
idle `/bin/cat` panes and 54 server tasks. Over matched 10-second `/proc`
counter intervals, warmed server CPU fell from 0.499% to 0.100% (-80.0%) and
voluntary context switching fell from 238.9/s to 3.4/s (-98.6%). The first
post-creation interval was excluded because it included the intentionally
separate process-identity warm-up workload.

Two additional experiments were measured but rejected and reverted, so they do
not count toward the ten retained optimizations:

- P40 replaced allocated Unicode lowercase comparison keys with an iterator
  comparator. It regressed representative name ordering from 4,031 ns to
  41,669 ns (+933.7%).
- P41 eagerly reserved the maximum 16 KiB output-burst capacity. It regressed
  the normal burst boundary from 43,215 ns to 46,840 ns (+8.4%).

Correctness coverage included manual and sorted tree order, empty and closed
subtrees, wide and deep trees, stable visible-row selection, Unicode names,
partial output bursts, repeated cancellation, a full wake pipe, duplicated
reader descriptors, and stubborn descendant teardown. The wake mechanism is
Unix-specific inside `ilium-platform`; other platforms retain their existing
reader behavior without acquiring Unix dependencies.

## Second deployment proof

The final release was rebuilt after the complete serialized workspace suite,
then installed to both `$HOME/.cargo/bin` and `$HOME/.local/bin`. Source and
both installed copies matched these SHA-256 hashes:

- `ilium`:
  `81911152722d97e34b733ea5f5479c4eb920ebc42a54adb0f27d4409abe73b52`
- `ilium-server`:
  `d9929c0cf9f429c432978ef94946b45e7e299ddd6fbe77f5ec0222f8870caf67`

An isolated 120x40 controlled tmux session loaded those exact paths. Its live
PTY showed the Codex fixture output, while the detached server classified it as
`Codex`, `Working`, and `Pursuing goal (5m)`. Killing the project session woke
and joined its PTY reader, removed the detached server, and left zero isolated
client/server processes. Formatting, strict workspace/all-target Clippy, the
full serialized workspace test suite, focused platform/PTY tests, and runtime
verification all passed.

## Third optimization pass

The third pass targeted the remaining cost of attaching and continuously
rendering one pane in a large, active session. The matched workload was a
266x68 terminal with 49 continuously repainting Codex fixtures, one selected
pane, and two warmed 20-second `/proc` counter intervals. The baseline was the
installed second-pass release rebuilt and exercised with the same fixture,
geometry, pane count, and isolated tmux harness.

Fourteen additional mechanisms were retained. Several rows are structural
event-count reductions rather than additive CPU claims: they share the same
output and redraw path, so summing their individual percentages would
double-count the same avoided frame.

| ID | Ownership and mechanism | Focused result |
|---|---|---|
| P42 | IPC attach distinguishes an interactive metadata attach from the legacy full-terminal replay contract. | Initial hidden replay parsers: 49 -> 0 (-100%). |
| P43 | The client sends its at-most-four displayed pane IDs as an explicit stream subscription. | Live terminal streams in the 49-pane workload: 49 -> 1 (-98.0%). |
| P44 | A newly visible pane recovers exactly from its journal watermark before live frames resume. | Visibility changes remain lossless while P42/P43 suppress hidden delivery; overlap is sequence-filtered. |
| P45 | The client computes displayed slots into `[Option<NodeId>; 4]` and allocates a `Vec` only when the subscription changes. | Hot comparison median: 16 ns -> 1 ns (-93.8%). |
| P46 | The server maintains one connection-aggregated pane-demand index instead of asking every connection writer to discard every hidden frame. | One synchronous demand decision replaces up to 49 IPC payload deliveries per output burst. |
| P47 | Hidden forwarders drain already-ready PTY chunks without allocating a merged frame or arming the 750 us coalescing timer. | Hidden burst merge/timer/IPC work is eliminated; the journal remains authoritative. |
| P48 | PTY output bytes use `Arc<[u8]>` between the journal and live broadcast. | 100,000 chunk clones: 9,152,304 ns -> 955,207 ns (-89.6%); 91.52 ns -> 9.55 ns per clone. |
| P49 | Continuous output activity fencing is capped at two revisions per second instead of twenty. | Activity mutation frequency: 20/s -> 2/s (-90.0%); gate benchmark 115,844 ns -> 7,211 ns (-93.8%). |
| P50 | Hidden activity-only events update the render cache without damaging the frame. | Repeated hidden activity revisions cause zero full TUI redraws after their first visible edge. |
| P51 | Hidden focus-checkpoint acknowledgements no longer redraw unrelated visible panes. | One cache mutation, zero frame damage when the acknowledged pane is not displayed. |
| P52 | Hidden terminal replay events advance their watermark/cache without invalidating the visible frame. | Recovery remains exact while hidden replay produces zero full redraws. |
| P53 | Agent-debug live events are broadcast only when that pane has a terminal subscriber; retained history remains available on demand. | Hidden debug delivery falls from every attached client to zero live deliveries. |
| P54 | Hidden output publishes only its first unread/unrestructured activity edges while continuing to advance authoritative revisions. | Continuous hidden output produces two edge broadcasts instead of repeated broadcasts; later subscription synchronizes the newest revision. |
| P55 | PTY forwarders cache terminal demand behind a monotonic atomic invalidation revision. | Stable output performs one atomic load per chunk; the demand mutex is consulted only after an attach/focus transition. |

The client-side damage classifier deliberately treats an activity transition
that changes the visible icon/status as frame damage; it suppresses only
events whose presentation is unchanged. Legacy lifecycle clients retain their
full-stream behavior. The request reader waits for each stream-selection
acknowledgement before executing the request, preventing Attach replay or
pre-Attach lifecycle output from racing the new filter.

Two experiments were rejected and do not count in the retained total:

- Publishing every hidden activity revision was replaced by edge-only
  publication after the first installed candidate showed 13.6-14.6% server
  CPU. The tree still advances the authoritative revision, so restructure
  fencing is not weakened.
- Parking hidden output forwarders behind subscription notifications regressed
  matched server samples to 14.8-17.6% CPU and also exposed an Attach-ordering
  race in its first form. The race was fixed and the experiment was then
  reverted because the measured regression remained.

### Third-pass aggregate result

| Matched 49-pane workload | Baseline installed release | Final retained release | Change |
|---|---:|---:|---:|
| Client CPU | 10.89% | 1.97% | -81.9% |
| Server CPU | 10.71% | 13.93% | +30.1% |
| Combined CPU | 21.60% | 15.90% | -26.4% |
| Client voluntary context switches | 268.9/s | 59.3/s | -77.9% |

The baseline samples were 22.91% and 20.28% combined CPU. The retained final
samples were 16.13% and 15.68% (client 2.05%/1.90%, server 14.08%/13.78%). The
table reports the midpoint of each two-sample pair. The server increase is
reported rather than folded into the much larger client gain: the server must
still parse and journal every pane's PTY stream and preserve activity fencing,
even though hidden IPC/render work is gone. The net process pair nevertheless
uses 5.69 percentage points less CPU on the matched workload.

Correctness coverage included legacy and interactive Attach ordering,
pre-Attach lifecycle requests, multi-client subscription replacement, journal
gaps and partial overlap, focus transitions, hidden activity/debug/replay
events, accepted input/output activity, split-pane visibility, snapshot
restore, live agent detection, scheduled input, and real PTY/TUI smoke tests.
Formatting, strict workspace/all-target Clippy, the complete serialized
workspace suite, and doctests passed after the final retained change.

### Third deployment proof

The final clean low-priority release build was installed to both
`$HOME/.cargo/bin` and `$HOME/.local/bin`. Source and both installed copies
matched these SHA-256 hashes:

- `ilium`:
  `6517def8ae80bdc5105fb3762a2de1d333dfb540744e47c9a48a934de15ffe32`
- `ilium-server`:
  `26eff2f8e39bb9b1369189d590b2fb5a8574857f8ff9da4a63e40302f8dfca09`

A fresh isolated runtime loaded those exact files, confirmed independently
through `/proc/<pid>/exe` and hashes of the executing images. It created 49
live Codex fixture panes, rendered the selected pane's continuously changing
PTY stream, and recovered another pane's current stream after a sidebar focus
change. The user's existing project session was not restarted.

## Fourth optimization pass

The fourth pass kept the third-pass attachment and rendering design, then
targeted the server work that remained even for hidden panes: one complete
parser/journal/broadcast transaction per kernel PTY read, plus a whole-host
process scan on every focused detection tick. The matched workload again used
a 266x68 terminal, 49 live Codex fixtures, one selected and client-focused
pane, and two warmed 20-second `/proc` counter intervals. Baseline and final
runtimes were isolated side by side and used the same fixture executable,
snapshot, pane count, geometry, focus state, and installed client.

Twenty-two mechanisms were retained. P56-P67 are deliberately listed as
separate avoided operations because each was independently present in the old
per-read path; their CPU effects overlap and must not be added together.

| ID | Ownership and mechanism | Focused result |
|---|---|---|
| P56 | The Unix platform adapter marks its private duplicated PTY descriptor nonblocking while retaining `poll` as the idle wait. | A ready-data drain can never wait for a future byte. |
| P57 | One poll wake drains every byte already queued by the kernel instead of returning after the first `read`. | Server read syscalls: 20,113/s -> 2,941/s (-85.4%) for the complete final pair. |
| P58 | Each PTY reader reuses a 64 KiB buffer instead of an 8 KiB buffer. | Large ready bursts remain one downstream transaction without per-chunk allocation. |
| P59 | Interrupted drain reads retry in place instead of abandoning the accumulated burst and repolling. | Signals do not fragment a ready burst. |
| P60 | Bytes accumulated immediately before EOF/EIO are delivered before the terminal close is reported. | Coalescing preserves the final partial frame instead of trading correctness for fewer calls. |
| P61 | Ready bytes share one parser write-lock acquisition. | Parser lock acquisitions scale with bursts rather than individual kernel reads. |
| P62 | Ready bytes share one `vt100::Parser::process` call. | Escape parsing crosses the API boundary once per burst. |
| P63 | Ready bytes share one screen-generation atomic update. | Generation writes scale with coherent parser updates. |
| P64 | Ready bytes share one screen-change watch notification. | Async initial-prompt observers receive one coalesced wake. |
| P65 | Ready bytes share one output-journal mutex acquisition. | Journal synchronization scales with bursts. |
| P66 | Ready bytes share one journal `Arc<[u8]>` allocation and one deque node. | Replay bookkeeping no longer fragments an already-ready burst. |
| P67 | Ready bytes share one broadcast-channel message and receiver wake. | Hidden and visible forwarders wake per burst rather than per kernel read. |
| P68 | A lagged hidden forwarder no longer allocates a full journal replay that no client can render. | Hidden lag recovery allocation: up to 32 MiB -> 0 until a pane is requested. |
| P69 | The same hidden-lag branch no longer broadcasts irrelevant replay IPC; visibility recovery remains journal-authoritative. | Hidden lag delivery: one session-wide replay event -> zero. |
| P70 | Stable detection batches reuse a refreshed process table for up to five seconds while screen classification keeps its existing cadence. | Whole-host `/proc` scan bytes: 4.48 MB/s -> 0.64 MB/s (-85.7%). |
| P71 | A cheap cross-platform PID liveness probe invalidates a cached positive identity immediately when its agent exits. | Exit detection does not wait for the five-second age ceiling. |
| P72 | Every user-forced detection generation invalidates process-snapshot reuse. | Enter/focus-triggered discovery remains immediate. |
| P73 | A pane without any prior identity generation always forces initial process discovery. | Startup classification never consumes an empty cache. |
| P74 | Stable positive identities reuse the existing process-tree conclusion while new screen generations are classified normally. | Visible activity/goal updates remain one-second responsive without rediscovering the same PID. |
| P75 | Stable negative identities are reused between scans, preventing a focused ordinary shell from rescanning the host every second. | Plain-shell process discovery is bounded by the same cache ceiling or a user trigger. |
| P76 | Agent-debug capture bypasses process-snapshot reuse. | Diagnostic mode retains fresh per-tick process evidence. |
| P77 | An unconditional five-second age ceiling refreshes even a live cached PID. | In-place `exec`, PID reuse, and unusual child-tree changes are bounded rather than trusted indefinitely. |
| P78 | Pane-local refresh needs (new pane, Enter/focus request, exited agent, five-second age, agent-debug capture) re-read only those panes' process subtrees plus the host's new, exited and reused PIDs, found by one `/proc` directory listing whose inode tokens reveal PID reuse. Identity caches are keyed to each pane's own table generation. | Real refresh on ni-vm (894 processes, one 32-pane batch of 73 subtree processes): 4,269 read syscalls / 1.24 MB -> 304 / 0.13 MB. Simulated minute with 150 panes at default cadences: 58,200 -> 5,327 estimated `/proc` reads (194,970 -> 5,522 with one pane whose pending request is never written back). |
| P79 | The whole-host process refresh is a once-a-minute safety net (`FULL_HOST_REFRESH_INTERVAL`), and only when some due pane needs fresh facts; non-Linux platforms keep the whole-host refresh. | Whole-host scans: about one per second live (inferred) -> at most one per minute. Enter/focus discovery latency and the five-second per-pane staleness bound are unchanged. |

### Fourth-pass aggregate result

| Matched focused 49-pane workload | P55 installed baseline | P77 final release candidate | Change |
|---|---:|---:|---:|
| Client CPU | 0.900% | 0.900% | 0.0% |
| Server CPU | 7.875% | 1.350% | -82.9% |
| Combined CPU | 8.775% | 2.250% | -74.4% |
| Server `rchar` | 4.479 MB/s | 0.640 MB/s | -85.7% |
| Server read syscalls | 20,113/s | 2,941/s | -85.4% |
| Client voluntary context switches | 13.73/s | 13.73/s | 0.0% |

The baseline samples were 9.10% and 8.45% combined CPU (server 8.15% and
7.60%). The final samples were 2.40% and 2.10% combined CPU (server 1.45% and
1.25%). The table reports each pair's midpoint. An earlier final-candidate
sample with no client-focused pane was discarded before comparison because it
did not match the baseline's one-second focused detection tier.

Correctness coverage includes interrupted/idle PTY reads, final-byte delivery,
raw output broadcast and replay, parser resize and wide characters, repainting
and scrolling fixtures, Attach and lag recovery, live Codex/Claude detection,
session discovery/rebinding, focus transitions, initial prompt delivery, the
real PTY-rendered TUI suite, every workspace unit/integration test, and every
doctest. Strict workspace/all-target Clippy and formatting also pass.

### Fourth deployment proof

After the test build crossed the repository's 10 GB threshold, the required
low-priority `cargo clean` removed 15.2 GiB. A fresh low-priority release build
then installed both executables to `$HOME/.cargo/bin` and `$HOME/.local/bin`.
Source and both installed copies matched these SHA-256 hashes:

- `ilium`:
  `7d1307d84e97945b437e45ab0c6a56c315a191a4b0b9b5928e466387d3639abd`
- `ilium-server`:
  `911eb5a6a45942dadba8e94ba176f44ef9fb77a042e9741512d066c989506e51`

A fresh isolated runtime launched from `$HOME/.local/bin`; `/proc/<pid>/exe`
resolved to those exact paths and hashing the executing images returned the
same values. It restored 49 live Codex fixtures, classified them as Working
and Pursuing goal, rendered their changing output, switched the selected pane,
and recovered that pane's current journal stream. A final installed-image
10-second interval measured 0.90% client, 1.50% server, and 2.40% combined CPU.
The user's existing project session was not restarted.

## Agent worktree Git status sampling (2026-09-26)

The ignored `measure_live_git_status_with_49_workspace_panes` integration
test creates 49 owned worktrees in a temporary repository, keeps their fake
Codex panes attached to an isolated server, and samples that server with
`pidstat -u -w -p <pid> 1 20`. The debug server averaged **0.60% CPU**
(0.35% user, 0.25% system) over twenty one-second intervals. This measures
the live two-tier coordinator together with the existing server loops, not
the coordinator in isolation or the final release TUI. The same temporary
repository test verifies dirty-count refresh, a mid-run branch switch, and
status replay on attach.

## Many-agent scale pass (2026-10-14)

**Method.** `tools/scale-bench/scale_bench.py` ran 50, 100 and 200 panes, each in an
isolated XDG directory and a controlled tmux session. Each run takes 3 samples,
10 s apart, of server and client CPU, threads, resident memory, read and write
syscalls, context switches, and per-keystroke round-trip latency (p50, p95, max).
Two release builds were made through ni-build from git snapshots:

- master `f8e59c6`: ni-build job `9df5a8fc34b44922b2d1ae7058c9a0a1`, exit 0.
- branch `c54621f`, which contains all of master plus this branch's changes: ni-build
  job `364efa1405f542fdbc086f7df4cae0fa`, exit 0.

Both builds used `NI_BUILD_CACHE=off`, which ni-build required on this host. The
binaries were not installed. SHA-256 prefixes: master `ilium` `9c910c49`, `ilium-server`
`bef7af05`; branch `ilium` `f236e9e1`, `ilium-server` `753c8f92`. Runs were
interleaved, master then branch, per pane count.

**Caveat.** One run per configuration, 3 samples per run, on a shared host with other
agents' jobs. Treat differences under roughly 20 percent as noise.

**Results** (latency in ms; CPU in percent of one core; syscalls and context switches
per second; server side unless marked client):

| Panes | Build | p50 | p95 | max | Timeouts | Server CPU | Server threads | Server RSS (MiB) | Server read syscalls/s | Server write syscalls/s | Server ctx switches/s | Client CPU |
|---|---|---|---|---|---|---|---|---|---|---|---|---|
| 50 | master | 63.3 | 124.3 | 172.9 | 1 | 8.4 | 260 | 39.0 | 1 771 | 336 | 2 395 | 22.8 |
| 50 | branch | 76.8 | 144.6 | 165.3 | 1 | 7.8 | 260 | 38.4 | 1 536 | 315 | 2 433 | 24.4 |
| 100 | master | 61.1 | 143.7 | 171.3 | 1 | 13.0 | 510 | 57.4 | 1 939 | 475 | 4 173 | 21.5 |
| 100 | branch | 42.9 | 99.9 | 107.9 | 1 | 12.4 | 510 | 56.7 | 1 885 | 583 | 4 652 | 19.0 |
| 200 | master | 55.9 | 103.7 | 124.1 | 1 | 20.4 | 1010 | 95.4 | 2 320 | 607 | 6 807 | 6.8 |
| 200 | branch | 52.7 | 93.6 | 108.1 | 1 | 19.6 | 1010 | 96.0 | 2 392 | 720 | 7 541 | 7.4 |

Every run recorded one latency timeout (`timeouts: 1`). Its source is not traced.

**Reading.**

- At 100 and 200 panes the branch has lower p50, p95 and max latency than master. At
  50 panes the branch is slower on p50 and p95. With 3 samples per run, only the
  100-pane p95 gap is clearly larger than the stated noise band.
- Server CPU, threads and memory are the same within a few percent for both builds.
- Read syscall rates match within about 10 percent. Write syscalls and context switches
  are about 10 to 20 percent higher on the branch at 100 and 200 panes.
- The 2026-10-10 section reported a roughly 40-fold drop in server read syscalls.
  That comparison used a different baseline, not `f8e59c6`. This run does not
  reproduce it against current master.

**Design targets: outcome.** Carried over from the 2026-10-10 pass. These were not
re-measured in this run.

| Target | Outcome | Reason |
|---|---|---|
| Sidebar row cache | Not done | Client CPU was 7 to 24 percent in this run, with no measured client hotspot to cache. |
| Sidebar row cache (2026-12-13 follow-up) | Partly done | Labels are composed only for drawn rows (P09). Drawn pane-row labels are reused across animation frames (P07, 2026-12-14); see the ledger. |
| Chatroom maintenance gated on file change | Done, unmeasured | Implemented with a unit test. The bench does not run a chatroom. |
| Pane-only broadcasts for single-pane mutations | Partly done | Queued-prompt acknowledgement and scheduled-input countdown send one pane update. Structural changes (add, close, move, rename) keep the full snapshot. |
| Codex transcript path caching | Not done | The bench does not exercise the transcript path, so there is no measured cost. |
| Cost tracking above 1024 panes | Not done | `MAX_PANES` in `ilium-client/src/cost_tracker/preparation.rs` is a capacity gate and stays at 1024. Measured targets stop at 200. |

**Not verified in this pass.**

- Verified on the branch source (identical to `c54621f`) through ni-build: strict
  `cargo clippy --workspace --all-targets` exited 0; `rustfmt --check` on the three
  changed Rust files exited 0; `ilium-pty` library and integration tests passed
  (79 tests, 0 failed; doc-tests excluded); `ilium-detect` tests passed (74 unit
  tests, plus the integration tests, including the one that spawns the fixture
  agent binary; all passed when the fixture package was built in the same run).
- `ilium-server` library and integration tests, run through ni-build on the branch
  and on master (`f8e59c6`): both show 583 passed and 12 failed. The 12 failing
  tests are the same on both builds, so the branch adds no failures. These are
  pre-existing master failures in the chatroom router, IPC connection and
  registry, direct-event, notification and state-subscriber tests; they are not
  fixed in this pass.
- The `ilium-server` IPC changes that the earlier pass flagged as breaking `new-pane`
  have not been re-checked against this build.
- The earlier 200-pane baseline problem (`new-pane` timing out at 5 s) was not
  re-tested on these builds.


The 2026-10-22 remote qualification used synthetic shell terminals on ni-vm,
127 existing panes plus each fresh pane, and 32 trials per workload:

| Workload | Median | 95th percentile | Maximum | Failed / censored |
| --- | ---: | ---: | ---: | ---: |
| Idle | 152.720 ms | 198.775 ms | 274.881 ms | 0 / 0 |
| Continuously busy | 200.661 ms | 281.910 ms | 309.655 ms | 0 / 0 |

Every trial had a complete correlated stage chain, preserved input echo, and
retained its final marker. The existing 128-pane selection gate also passed.
Remote runtime receipt: `14dd40ad34874a62baf5fe79af8932da` (exit 0, stable
source, verified cleanup). Server raw-read-to-publication parsing was at most
6.254 ms; client parsing is included in the later delivery-to-frame interval
and was not separately timed. These measurements do not identify parser
service as the bottleneck, so parser worker count remains unchanged. The
keyboard shortcut exercises the same New Terminal action as its toolbar
button; this is not a mouse-menu timing or a real-agent CLI startup measurement,
and it does not establish the cause or resolution of the user's live incident.

## Git status: change-driven cheap probes (CPU reduction round 2, S7)

`ilium-server/src/git_status.rs` no longer runs the cheap HEAD probe of every worktree pane every 10 s.
A shared `ilium_platform::dir_watch::DirWatcher` (one inotify handle and one reader thread, owned by the
coordinator and joined when it is dropped) watches, non-recursively, each worktree's root, per-worktree
git dir and its `logs`, the common dir, and `refs/heads`/`refs/remotes` with their first-level
subdirectories. A notification schedules one cheap probe 400 ms later (bursts coalesce); the fallback
period of a watched pane is 60 s. Staleness trade-off: the full dirty counts were already request-driven;
branch/ahead-behind after an event now lag about 0.4 s, and changes the watches cannot see (deeply nested
refs, unusual git layouts) lag up to 60 s. The coordinator does not know which pane is displayed, so no
pane keeps the 10 s cadence. Panes whose registration fails (inotify limit, non-Linux) keep the 10 s timer.
Not yet measured end to end.

## PTY threads per pane: shared reaper and deadline worker (CPU reduction round 2, S6)

Each pane used to own five OS threads (`pty-read`, `pty-write`, `pty-owner`, `pty-queue`,
`pty-child`; six on Windows). Two of them are now process-wide: one `ilium-pty-reaper` thread
watches every PTY child (one `poll(2)` over all pidfds plus a wake eventfd, via
`ilium_platform::child_exit_watch::ExitPoller`; children without a pidfd keep the bounded
50 ms -> 1 s polling on the same thread), and one `ilium-pty-deadlines` thread settles queued
commands of every owner queue by deadline or cancellation (it holds queues weakly and is poked only on
admission, cancellation and close, never on writer completions). Both threads retire when they own no
work and restart on the next spawn. Per pane: 5 -> 3 threads on Unix (6 -> 4 on Windows), so
`PTY_WORKERS_PER_SESSION` and each session's quota debit drop accordingly; at 153 panes about 300
fewer threads. The shared reaper never blocks on one pane (it only `try_lock`s a child, retrying a
held mutex on a 2-50 ms backoff) and contains a panicking child implementation to that pane. The
blocking reader, the transport writer and the state owner stay per pane: the owner can legitimately
block up to its 2 s parser-lock budget or in a native resize, so sharing it would let one pane stall
others, and the writer lives in `ilium-platform/src/pty_io`. Not yet measured end to end.

## Codex goal reads: persistent sandbox worker, vfork launch, memoized contexts (CPU reduction round 2, C2/C10)

After the round-1 change gate, a Codex goal read still started a fresh `bwrap` + `python3` sandbox for
every query whose database had changed, through a real `fork` of the client. Now
`ilium_platform::codex_goal_reader::CodexGoalReader` (one thread per goal service, so it lives exactly
while Codex panes exist) keeps one persistent sandboxed worker per provider home and sends it one
request line per query (`codex_goal_query.py --serve`). The worker opens a fresh read-only SQLite
connection per request, so no snapshot or lock is held between queries; it recycles itself after 512
queries or 2.5 s of its 5 s CPU limit. Every reply is accepted only if the pinned database, WAL and
shared-memory files are still the ones the worker was started on; otherwise the worker is discarded and
the query retried once on a new one. A timeout, an oversized or out-of-step reply, or an exited worker
also discards it; idle workers stop after 10 minutes. The thread is required because
`bwrap --die-with-parent` follows the starting *thread*. Every sandbox (persistent or one-shot) is now
launched with `clone(CLONE_VM | CLONE_VFORK)` on a private stack instead of `fork`, so the large client's
page tables are never copied; the child applies the same rlimits, `no_new_privs`, three inherited
read-only descriptors and close-on-exec sweep as before. The goal store's per-tick context map is rebuilt
only when a Codex pane's identity changes (borrowed comparison, screen phases refreshed in place), and the
render-time goal lookup no longer clones four strings and paths per call. Unit measurements: 100 pool
queries -> 1 worker spawn (was 100 sandboxes); 6 reads through the reader -> 1 sandbox; 1,000 store ticks
-> 1 context rebuild (was 1,000). Not yet measured end to end.

## Transcript readers: one shared change watcher (CPU reduction round 2, B1)

The client's transcript readers used to re-check their files on timers whether or not anything had
been written: the last-prompt toolbar (a read job plus `stat`s every 3 s per agent pane), Claude goal
reading (open plus `fstat` per tick), the model icons (two `lstat`s per Claude pane, an open plus
`fstat` per Codex pane, every 3 s for displayed panes) and background Claude statistics passes. One
process-wide `ilium_platform::file_watch::FileWatcher` (one inotify handle, one thread owned by
`ilium-client`'s run loop and joined when it ends) now watches each transcript folder once, never each
file. A reader takes a token before it stats or reads a file. On its next timer it asks the watcher,
without a system call, whether that file changed since the token; if not, the job and its `stat`s are
skipped and the timer cadence stays the same. The watcher thread coalesces events over 200 ms, but
every query first applies events still queued in the kernel (one non-blocking `read(2)`, shared by
queries less than 2 ms apart), so a reader sees a write as soon as its old `stat` would have. Any doubt answers "unknown" and the old checks
run: no watcher, a failed watch or watch limit, a network or FUSE filesystem, a queue overflow, a
sub-agent tree over 64 folders, and Codex statistics (whose child rollouts span every day folder).
A 60-second safety pass re-stats every watched file and sends a folder whose changes arrived without
events back to timed checks. Expected effect: an idle agent pane no longer submits a read job or
touches its transcript each tick. Not yet measured end to end.

## Goal identity proofs: reuse per process identity (file-access reduction, items 4-6)

A strace of the client with 39 panes (24 Claude, 10 Codex) counted about 1,200 file system calls per
second, most of them from goal identity proofs. Each Codex goal request (one per pane every 3 s) ran its
full thread-binding proof twice, about 169 calls each time: `/proc/N/environ` twice, two `/proc/N/fd`
scans, `/proc/N/stat`, `canonicalize`, the rollout metadata parse and the database fingerprint. A busy
Claude pane ran a similar chain of about 196 calls per read, including two session-record proofs that
each read `/proc/N/net/unix`. A successful proof is now kept per `ProofKey` (pid, pidfs inode, identity
generation, session, project, transcript path) and reused for at most 60 s
(`session_goal_custody::REPROVE_INTERVAL`). Each reuse still checks:

- that the same process is alive (pidfd plus pidfs inode);
- that the transcript path still opens the same file (device and inode). For Codex an unchanged
  shared-watcher stamp vouches for the rollout without any system call.
- Codex: the cached goal answer stays valid while the goal database fingerprint is unchanged (two
  `lstat`s).
- Claude in record mode: an unchanged session-record stamp (one open plus `fstat`). Claude in
  descriptor mode: one exclusive descriptor pass.

The two descriptor scans (`only_transcript_open` and `process_has_open_file`) were merged into one
pass, `process_info::transcript_descriptor_ownership`. It does one `readlink` per descriptor and a
`stat` only for `.jsonl` candidates, comparing device and inode. Canonical paths are remembered per
identity through `ilium_agent_session::CanonicalPathMemo`, held by the goal proofs and by each model-icon
entry. Claude model reads no longer build a transcript locator they never used.

Expected effect, estimated rather than measured:
- an idle or busy Codex pane drops from about 340 to about 10 calls per 3 s tick;
- a busy Claude pane drops from about 196 to about 15 calls per read;
- about 300 readlink calls per second from repeated `canonicalize` mostly disappear.

Not yet measured end to end.

## Server process reads: parent-only host scan, procfs identity guard, pidfd re-check (file-access round)

An strace of a 39-pane release server showed three process-reading hot spots. All three are now
cheaper. The answers callers get are unchanged, except for the cases listed under "Semantic notes".

- **Detection's process table** (`ilium-server/src/detection.rs` `refresh_process_table`, new
  `ilium-server/src/host_process_index.rs`). The table used to read `stat`, `status` and
  `cmdline` for every new or reused host process (about 1,985 distinct processes in 35 s, only 39
  of them pane processes). It also ran a whole-host sysinfo pass every 60 s, about 28,500 calls
  in 3 s. Now a host process costs one `stat` read for its parent PID when it is first listed
  (`ilium_platform::process_facts::read_process_parent`: open, one `read`, close). sysinfo only
  reads the processes that some terminal pane's root reaches through parent links, recomputed on
  every refresh. It also reads what keeps the table correct: exited and reused table PIDs, the
  scoped subtrees, and processes whose parent could not be read. The 60 s full refresh re-reads
  parents for every PID, with `stat` only, then sysinfo re-reads the table and the pane trees.
  Identification only walks down parent links from pane roots, so the dropped processes could
  never have been selected. Session id and tty matching would add nothing for the same reason.
- **Agent identity guard** (`ilium-server/src/agent_identity_guard.rs`). The guard no longer
  builds a fresh sysinfo `System` per check, which re-read `/proc/stat` and `/proc/uptime` each
  time. It now opens `/proc/<pid>` once and reads `stat` and `cmdline` relative to that handle,
  so both reads come from one process instance (`process_facts::observe_process_identity`). It
  computes the birth second as sysinfo does, using a boot time cached next to the detection
  table's own reading. When the birth does not match, or on non-Linux platforms, it falls back
  to the old fresh-`System` check.
- **Captured-process re-check** (`ilium-platform/src/process_control.rs`
  `captured_process_is_current`). This used signal 0 plus a `read_to_string` of `stat`, about ten
  reads each time. It is now one `poll(POLLIN, 0)` on the held pidfd. A live pidfd means the
  process is not reaped, so its PID cannot belong to another process. Every remaining `stat`
  read in that module uses one `read` into a 4 KiB stack buffer (`ilium-platform/src/proc_stat.rs`).

**Expected effect** (estimated from the strace counts, not yet re-measured):

| Hot spot | Before | After |
|---|---|---|
| Identity guard | about 190 calls/s | about 8 calls per check (2 opens, 2 reads, 3 closes, plus the directory open) |
| Captured-process re-check, server | about 160 calls/s | 1 `poll` per check |
| Captured-process re-check, client | about 100 calls/s | 1 `poll` per check |
| Scoped refresh | `stat`, `status` and `cmdline` of every new host process | 3 calls per new host process, plus full reads of new pane processes only |
| Full refresh every 60 s | about 28,500 calls | about 3 calls per host process, plus sysinfo reads of pane trees |

**Semantic notes.**

- If a thread-group leader exits while its other threads keep running, `stat` shows `Z`, but
  the pidfd is not readable. The re-check now reports such a process as current. The process
  is still running and still owns its PID.
- A process whose command name is not valid UTF-8 no longer makes `stat` parsing fail.
- A process that a subreaper reparents into a pane is still found only at the next full
  refresh, as before.

**Not verified in this round:** compilation, tests, Clippy and an end-to-end strace. The
coordinator builds and tests the combined change on the remote host.
