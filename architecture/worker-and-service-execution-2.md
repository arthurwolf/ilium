Presentation shutdown retains its completion receiver and original output
failure across cancelled waits. The existing platform supervisor notifies the
presenter only after native join, thread-local destruction and custody release;
the presenter checks that physical result before returning success. It creates
no observer thread or per-call blocking task. Output drain and physical exit
share one five-second deadline, and observation failures retain the actual
ticket and any original output error. This source seam and formatting checks
are integrated; the real TLS and blocked-output cancellation tests are authored
but remain unexecuted pending the client verification stage.

Transcript metadata parsing can use the existing CPU bank through the bounded
locator's supplied parser. Synchronous filesystem traversal and receipt waits
belong to an admitted persistent I/O coordinator, outside the finite I/O bank;
a finite I/O callback must not synchronously wait for nested CPU admission.
Canonical project/store checks remain with the locator after raw parsing.
The parser boundary has passed its 19 native library tests, strict lint and
release library build. Those checks do not prove conversion caller offloading,
physical child cleanup or coherent client/server release behavior, which remain
separate integration requirements.

`Client.child` gives related producers independent feature limits beneath one
aggregate parent. Admission charges every ancestor; sibling identities cannot
multiply that parent's jobs or bytes. The ownership depth is bounded to eight.
The client's general preparation parent allows512 MiB of inputs and512 MiB of
results collectively across interactive and standalone banks. Process-shared
admission groups separately bound all decoder banks to128 MiB and all encoder
banks to128 MiB, bringing the process ceilings to768 MiB per dimension. Multiple
readers awaiting frame bodies cannot consume the encoder's directional headroom.
A dedicated codec CPU thread avoids waiting behind lengthy document jobs. These
declarations still require queued payloads and installed projections to retain
their own charges; bank shutdown does not close an independent bank's group.

The encoded-output retirement component is source-integrated in the canonical server (2026-10-07): the exact event and frame share a preadmitted retirement envelope; storage attaches before finite codec credit is released, and delivery watermarks advance only after socket flush. Nine writer-path cases passed against the earlier canonical source snapshot. Later isolated output-batch and retirement candidates passed red/green regression qualification, strict Clippy and optimized server builds: the output candidate passed 497 server tests; the retirement candidate passed 504, including nine retirement cases. Those candidates were not applied to the canonical tree or installed. The live tree now differs from the output candidate on all five owned server source paths and from the retirement candidate on four of five, so neither result qualifies current source. current-source server tests, strict lint and release qualification remain open. Raw producer queues and preattachment cancellation also remain uncovered.

The current server IPC path still has uncovered ownership boundaries. Its raw
1024-entry broadcast queue lacks admission for retained payload bytes before
fan-out; many ordinary events in the 64-entry per-connection direct queue still
carry no producer lease. Production attach and lag recovery reserve estimated
terminal payload, tree snapshot and detection-evidence storage before cloning,
outside pane locks. Visible-pane replay separately reserves its estimated PTY
payload before copying. Attach and lag recovery recheck their tree snapshot;
replay paths fence the PTY session and sequence before copying. Each path carries
its applicable lease in the `DirectEventSender` envelope through codec work and
socket flush. This protects those admitted allocations, but
general broadcast payload construction still precedes admission,
so queue entry counts do not bound all bytes across clients. The admitted state
builder checks tree equality and PTY session identity; it does not yet publish a
single immutable revision spanning all state sources, so broader snapshot
ownership still needs review. Before the encoder retirement change,
completed encoded frames retained finite encoder job credit through socket flush;
two blocked connections could exhaust the shared two-job encoder tenant.
The focused PTY regression `replay_estimate_fences_copy_when_new_output_arrives`
passes against the new estimate/revalidation API. It checks that output arriving
after estimation cannot make replay copy beyond the admitted prefix; it does not
qualify the complete server caller graph, strict lint, release build or live IPC.
The current server library also passes `cargo check -p ilium-server --lib`
(exit 0, monitor78), but its runner captured no source manifest and the compiler
reported nine warnings, including test-only recovery builders and unused imports.
This is compile evidence, not stable-source or strict-lint qualification. That
runner captured no source manifest, and no matching `ni-vm` snapshot receipt is
available; it cannot qualify the current source. A fresh immutable remote build
remains required.
Performance acceptance is separate: the client emits successful-frame trace
fields for animation request-to-emission, completed-frame age, prepared-frame
age and output duration (`src/ilium-client/src/lib.rs`). `PERFORMANCE.md` records
that these events still need a source-hash-bound real-PTY harness to associate
marked input with successful presentation, report p50/p95 distributions, and
collect paired client/server CPU and peak RSS for cached animation, live
animation and a large editor document. The source-stability caveat for benchmark
monitor82 also remains until its final manifest and receipt are audited.

The full producer boundary remains an internal owned-event envelope: admission
must precede every payload clone, and its byte lease must travel with the event
through the direct or broadcast queue and the socket writer until flush or
retirement. The server broadcast ring and production connection writers now
share immutable `Arc<ServerEvent>` payloads, avoiding a deep clone for every
subscriber. Production connection writers also subscribe to the bounded ordered
event journal before attach and advance each journal cursor only after socket
flush or an intentional terminal filter. Legacy broadcast producers remain
the production source of session events, and connection writers still consume
both paths; producers must not publish the same event to both until the writer
has a single-delivery transition contract. Event-journal producer migration is
therefore not complete, and cross-path total ordering and broadcast admission
are still incomplete. This does not yet admit the retained broadcast bytes: the ring is
still bounded by entries only, and each writer conservatively accounts for the
event backing again while retaining its encoded frame. Queue entry limits still
bound handles, while the process-wide byte budget bounds individually admitted
writer and producer allocations. Production direct replies now reserve enough
shared process storage for the retained event and encoded frame before entering
the 64-entry queue, and carry that lease through socket flush. Supplied leases
must share the process quota root and cover the encoded output; if an
authoritative replacement snapshot outgrows a lease, the writer obtains an
exact output lease while the codec result-retention guard still owns it.
Admission begins at the sender boundary, after producers may already have
constructed or cloned their event payloads; large producers still need earlier
reservation. Broadcast events remain outside byte admission. Text Trigger configuration
updates reserve ordered journal storage before cloning and accepting changed
rules; refusal leaves the prior rules and revision active, while identical rules
do not create a new revision or event. This producer path is source-integrated
but still awaits current-source server tests.
The legacy `state_synchronization_events` test builder and the live PTY forwarder
recovery broadcast still call copy-producing replay helpers without producer
admission. Client projection maps progress, prompt, status, evidence and Git
facts to per-pane state slots, making them candidates for latest-value
replacement only when their revision and related-field ordering are preserved.
Terminal byte sequences, debug-log appends, voice offers/results, workspace
completions, correlated replies and error notices have distinct ordered effects
and must remain in custody. Converting `ServerState::broadcast` therefore needs
an ordered bounded overload contract, because its current synchronous send
cannot wait for admission. These are remaining integration requirements, not
claims about the current raw `ServerEvent` queues.
Current application broadcasts converge on `ServerState::broadcast`, while
`handlers::send_direct` and explicit workspace/voice reply paths converge on the
bounded direct sender. Attach and recovery snapshots, plus selected PTY replay
paths, carry producer leases; ordinary direct replies receive queue-boundary
leases, while synchronous best-effort progress-wait completion still reports
refusal only as a boolean and relies on its documented CLI status-poll fallback.
The direct queue change does not admit payload construction before the sender
call, and the broadcast path still needs a complete admission audit that
preserves ordering and refusal behavior.
The current accept loop already caps active IPC connections at 64, and each
connection's direct queue holds at most 64 events, so queued direct-event handles
have a 4,096-entry cross-client ceiling. The broadcast ring separately holds at
most 1,024 entries. Preserve these existing limits; the process-wide 512 MiB
storage lease bounds payload bytes, while event-count limits remain necessary to
bound small envelopes and queue metadata.

The client normal publisher retains a refused head and tail. Canonical
final shutdown now keeps its request iterator and actual
FIFO flush receiver outside cancelable futures, reserves a queue slot before
taking an original, and returns unpublished originals and their admission guards
in a typed error after terminal cleanup. Current-source tests cover closed
writers, canceled publication, canceled flush without replay, and failed flush
uncertainty. A source-stable canonical client test binary also passed 24 selected
native cases: eight bank-shutdown, six request/flush, four startup-audio, three
App-preview, two onboarding, and one control case. Its receipt records 1,229
source hashes with no drift and a stable binary/runtime. This is focused
integration evidence, not a full-suite result; the two stream/codec cases, full
client native suite, full App cleanup integration, strict lint, release,
isolated-terminal, physical host-enumeration, and matched performance checks
remain open. Its receipt was kept in
a scratch evidence folder (deleted 2026-10-10).
Two regressions
target the zero-request case: a queued but unacknowledged barrier still owns
an unresolved receipt even when the accepted-prefix count is zero. The current
cleanup predicate now retains both pending and closed receipts independently
of the accepted-prefix count. Two native component cases reproduce the original
failure and pass with the correction; complete-client qualification remains
pending. Prepared-command
successors and CPU retirement of the complete failed root still require
integration and qualification. Queue publication, transport flush and server
acceptance remain separate facts.
The frozen real-server baseline reproduced four exact native assertions:
encoder starvation with two blocked transport flushes, stale trigger delivery
after an A-to-B-to-A edit, missing authoritative resynchronization after a
failed earlier delivery, and coordinator destruction of the original matcher
engine. Its compiler passed and every case reached its intended assertion;
these are component failures, not live TUI measurements
(`ilium-worker-server-baseline-879-1321/gate001/primary-audit.json`).
Private trigger corrections, complete-chunk output batching and a same-pass
encoder transfer into the existing shared byte ledger now pass the frozen
server library suite: 497 tests passed and nine were ignored, including all
six new output-batching cases and nine trigger/encoder cases. All-target strict
lint and an optimized server binary also passed. The original byte-ceiling
regression was reproduced separately. An earlier qualification mistakenly
reused the baseline executable for the candidate; the successful retry used
separate targets and verified distinct test inventories and executable hashes.
Eight gate logs, final binary identity, child reaping and scratch removal were
independently audited. This private binary is retained, not installed or active
(`ilium-worker-output-qualification-879-1335/primary-audit.json`).
That first transfer bounded retained storage but still dropped its directly
owned event and frame on the writer task after flush, error or cancellation.
The private three-file successor now places the exact event and its single encoded frame in one
bounded retirement envelope. Codec retention attaches before submission,
covering abandoned result receipts; persistent storage attaches before finite
codec credit releases. All nine actual writer-path retirement tests now pass,
alongside the full frozen server suite: 504 passed, zero failed, nine ignored.
All-target strict lint and an optimized server binary passed. An independent
audit verified five gate logs, all 22 required retirement/trigger/output cases,
release identity, child reaping and scratch removal. The retained binary is
not installed or active (`ilium-worker-retirement-qualification-879-1339/primary-audit.json`).
General raw broadcast and nonterminal direct-message admission before attachment
remain unimplemented. Initial attach and terminal recovery now carry a producer
lease through the bounded direct sender; compilation and native verification are
pending. The private client
shutdown caller keeps
its actual iterator and FIFO flush receipt in the preadmitted complete root;
queue publication, physical flush and server acceptance remain separate facts.
That caller has passed source review and parsing only. The asset-complete
request-drain component reproduced the original lost-request assertion, then
passed four ownership cases and eleven standalone connection/IPC cases, strict
all-target lint and an optimized library build. Its 80 frozen inputs remained
unchanged and its children and build target were retired. Six tests requiring
the complete App remain deferred; this component result does not qualify the
root caller or complete client (`ilium-worker-request-drain-879-1318/gate003/primary-audit.json`).
The private client candidate also contains prepared commands. Its private
connection successor preserves those commands and admitted name/project leaves;
the tested ordinary-request component cannot replace that successor unchanged.
The canonical client currently stores `Vec<AdmittedRequest>` in its outbox;
prepared-command migration is a separate pending integration, rather than an
existing canonical queue variant.

Current producer inventory for pre-encoding server admission (2026-10-07):
`ServerState::broadcast` still accepts raw owned events and sends them through
the 1024-entry broadcast channel. Production callers are in `state`, `lib`,
`scheduled_input`, `progress_monitor`, `detection`, `text_triggers`,
`agent_debug`, `text_trigger_config`, and `ipc::handlers`; their broadcast
payloads remain unadmitted. The connection owns the broadcast receiver and the
64-entry direct-reply channel. Direct producers and retained sender owners in
`ipc::handlers`, `workspace`, `workspace_prune`, and `voice_relay` now use the
typed bounded sender. Production direct replies reserve shared storage for the
retained event and encoded frame before entering that queue, and hold the lease
through socket flush. Attach, lag-recovery and visible-pane terminal history
also carries a producer lease from before replay cloning, with session and
sequence revalidation. Other direct payloads are charged at the sender boundary
after their producers may already have allocated or cloned them. The handler's
`tree_snapshot` clones under a read lock before publication, while
`VoiceRelay::offer` copies sentence strings before awaiting queue capacity.
Broadcast payloads remain outside byte admission. Complete upstream admission
must account for construction, queue residence and each retained consumer,
while preserving ordered replies, voice acknowledgements, replay and lag
recovery. Current-source Cargo and native verification remain pending.

The broadcast replacement must reserve before constructing or cloning an
event. A synchronous semantic producer needs a nonblocking permit before its
mutation is committed; refusal must leave the operation available for an
explicit retry, rollback or failure result. Async producers may wait for
admission only while retaining their original ordered operation. Latest-value
projections may replace an older value only when revision and related-field
ordering make that safe; one-shot events keep their order and custody under
pressure.

Attaching a byte lease to the existing Tokio broadcast value is not by itself
a bounded-retention solution: the ring retains up to 1,024 values even after
individual receivers advance, so leases may stay pinned until overwrite and
block unrelated producers. Either give the ring a separately bounded byte
budget with explicit eviction and resynchronization rules, or replace it with
an owned fan-out hub whose subscriber mailboxes have bounded event and byte
capacity and explicit lag recovery. Fan-out should share one immutable payload
allocation; each retained mailbox handle is charged, and the payload lease is
released only after the final queued consumer flushes, retires or is removed.
Tests must prove refusal happens before the event builder runs, fan-out does not
duplicate payload allocation, byte pressure applies while event slots remain,
leases release after flush or drop, and overload preserves ordered semantic
events or reports an explicit recovery disposition. This is the target
contract; the broadcast ring and general direct-event producers do not yet
implement it. Selected attach and recovery producers use the direct queue's
optional lease envelope, which is only a partial implementation.

Assembly rejected their conflicting connection postimages explicitly. A private
successor now rebases the drain custodian and publication permit onto the complete
`OutboundRequest` envelope, preserving prepared commands, admitted name/project
leaves and all existing connection tests. The current private assembly includes
37 source targets with internally consistent successor hashes, including three
board editor domains. The complete client preflight subsequently rejected
assembly against its 2,047-file frozen baseline before invoking Cargo: several
chains started at later predecessors and one animation collector forked from
an older inference caller. The collector fork is now reconciled. An audit
recovered seven exact initial files and verified 47 earlier source edges;
six historical initial byte images remain unavailable. Six new composites
against the actual frozen baseline now preserve the reviewed latest sources;
independent exact patch replay passed for each. The complete private graph
now selects 86 targets and preserves the earlier prerequisite edges. The
asynchronous worktree caller and later shutdown assembly have independent
exact replay checks; twelve shutdown edges across eight targets replayed
without changing the earlier source selections. Board preparation now uses its
existing completion wake before writer admission closes. Animation installers
and the complete animation/location controller integration remain source
prerequisites before compilation. Pending native qualification is recorded
separately from missing source, so the compiler runner does not require tests
to have already passed before compiling. This does not reconstruct the missing
historical images or qualify the current workspace.
The worktree test migration exposed a hidden-parent reply mismatch: incoming
repository facts and errors accepted the original parent beneath a choice
dialog, but their collectors checked only the top-level mode. Two private
successors use the existing parent lookup for collection and installation while
retaining project and exact dialog identity fences. Both pass scoped formatting
and exact patch replay. Discriminating success/error retention tests are authored
and preserve the original allocation pointers and complete accounting; their
native qualification remains outstanding.
Private preservation
patches retain the baseline's CPU-decoded Settings dispatch, original editor
accessors and admitted prompt fixtures alongside newer board/debug changes.
These patches pass formatting and exact replay, not compilation.
The private startup-failure successor constructs animation defaults inside the
existing admitted I/O job and keeps them in the same retained startup output as
the home path and read error. Four source facets pass independent hash and exact
patch-replay checks; their native tests remain unrun. The proposed App aliases
must be installed before UI access. Source review caught a bootstrap call to an
uninstalled home alias; the sealed client composite now passes
the existing session-directory fallback directly to the I/O job. The animation
surface/worker settings-handle migration remains private and unfinished.
The board
domains capture the original model and command, prepare
a validated candidate on CPU, and publish saved state only after the existing
ordered writer acknowledges durability. Unknown write outcomes retain both
models without automatic replay or rollback. Nine board patches replayed
exactly against their sealed predecessors; the 17 authored board tests, seven
prepared-command drain tests and full-client compilation remain unqualified.
Direct filesystem cleanup also needs to advance accepted preparation before
closing writer admission. An accepted editor writer may already hold a source
promise while its CPU `SaveSource` operation is still pending. The private
editor shutdown facet reuses the actual loan completion path without scheduling
defaults or replay, and retains one shared five-second deadline. Both patches
have independently verified hashes and exact replays; compilation and native
save/readback checks are unrun. Accepted board preparation and closing
instruction commits need the same ordering before their writers close; those
consumers remain integration prerequisites. On deadline, the outer cleanup
retains the whole App rather than claiming unconfirmed writes were saved.
Instruction shutdown must distinguish draining from ordinary user cancellation:
the existing Cancel path cancels preparation and forbids body submission, so
it cannot finish an accepted commit before writer admission. A private parent
facet now reconciles the same original completion without invoking the normal
dialog pump. Its acknowledgement logic is byte-identical to the original,
with exact patch replay and scoped formatting verified. Session draining and
cleanup caller integration remain outstanding; native persistence checks have
not run. Previously user-cancelled sessions must never be resubmitted by shutdown.
The private cleanup caller now drives accepted family preparation before using
the cancellation-retirement helper, which otherwise cancels live CPU receipts.
Both normal and error cleanup filesystem calls pass the existing native input
parent to the drain. Success must also require that parent's original completion
has actually reconciled: taking an App notice alone is insufficient when parent
identity validation fails. Exact caller replays and source checks passed; the
combined native-parent fence and shutdown integration remain uncompiled.
The shutdown fixtures also need a constructor that explicitly omits implicit
test workers. Ordinary test `App::new` initializes several owners through the
global test bank before a fixture can inject its own clients. Replacing those
owners afterward cannot prove that only the isolated bank was started. The newer private fixture assembly selects 91 sources and preserves the previous
baseline, lock and source edges. Independent replay verified its nine assembly
stages; three helper newline corrections are composed as separate exact facets.
Private test-only constructor facets omit all 13 direct and nested shared-bank
acquisitions while preserving ordinary defaults. Four actual App/native-parent/
ordered-writer shutdown cases and corrected editor-save fixtures use that seam;
exact patch replay and formatting passed, but compilation and native execution
have not run. These source checks do not establish isolated resource bounds.
The separate frozen 2,074-file incomplete-source client diagnostic exited 101
with 308 compiler error records and no native tests. Source hashes were stable;
the runner was reaped and both owned scratch directories removed. Besides known
animation/location gaps, shared retirement handles around board rollback models
require `Sync` that their UI textareas cannot provide. This needs an explicit
single-owner model transfer and immutable projection, preserving rollback.
The diagnostic also omitted the qualified conversion candidate. A newer private
assembly incorporates its 23 exact postimages, including two explicit predecessor
bridges, and adds only the existing local execution dependency to the conversion
package's lock entry. Unrelated lock changes remain rejected. The combined client
and ordinary prompt/value caller integration are still uncompiled; package-level
conversion tests do not qualify the full client or current workspace.
The subsequent private assembly selects 125 sources, including the sealed
13-source location preparation and save controller. Its App patch commutes
with the newer shutdown and isolated-test constructor facets; inverse replay
restores the exact previous App. The mouse merge replaces only the location
handler, preserving the newer search and pointer ownership changes. An initial
patch attempt encountered already-applied formatting hunks; the recovered merge
preserves every unrelated byte and retains the failure evidence. No location
native case or combined compiler gate has run. Two further private caller fixes
use the initialized process quota for conversion startup and retain the same
worktree opening request after a lost or already-consumed receipt. The latter
includes an authored, unrun actual CPU receipt ownership regression. Board model
transfer, ordinary value-dialog producers and the broad animation source and
render integration remain active prerequisites to full-client qualification.
Editor runtime caller reconciliation must preserve both ownership and existing
admission. A private exact title-inference facet now classifies owned and loaned
editors as nonterminal panes. Restructure and control snapshots have prepared
immutable editor-context consumers, but their context producers, module/test
registration and fallible App caller remain outside the selected assembly.
The reviewed snapshot candidate would also revert shared catalogue capture to
UI iteration and serialization; only its editor hunks were retained privately.
Projected editor operations must retain their existing snapshot scratch debit
when adding context preparation cost. Replacing that debit with context cost
would leave accepted snapshot allocation unaccounted for. These consumers remain
uncompiled and unrun; source review does not establish complete editor offload.
Three private producer facets now prepare editor context on the existing CPU
load and bulk-operation owners. They preserve the newer generic pane/worktree
fences, acknowledged windows and context-aware editor operations. Both initial
and projected loans retain the augmented scratch cost for retry, and projected
operations add context cost to their existing snapshot cost. Exact patch replay
passed; the pane and bulk files pass single-file formatting. The filesystem
facet retains two inherited formatting differences. Helper/module registration,
fallible App callers and context-refresh test adapters remain outside the graph;
these prepared producers have not compiled or run. Context refresh must use a
distinct operation fence kind rather than the existing prompt-snapshot kind.
The latest private assembly selects 127 sources after six exact board-transfer
patch replays. Mutable board models and rollback acknowledgements have single
owners; immutable read views exclude textareas. The same original model returns
through a bounded loan channel, and presentation surfaces install only after
the actual terminal flush acknowledgement. Read capacity is computed by the
existing I/O producer and CPU candidate preparation, avoiding UI column scans.
The original and candidate textarea declarations remain conservative; legacy
board edits and persistence capture are still open boundaries. Compiler and
native tests have not run on this assembly.
Independent editor producer review verified forward and reverse replays and
preserved retry and snapshot accounting. A prepared successor assigns context
refresh fence kind 20 and makes the editor path read-only outside its owner,
with a setter that invalidates context identity. Exhaustive caller migration
and current-API native fixtures are required before selecting that successor.
The older displaced client-library check was recovered from its original exit
receipt: compiler 101, stable source, no native execution, both recorded runners
absent. Its diagnostics are retained and its two disposable directories removed.
The subsequent private assembly selects 150 sources, adding the context helpers,
fallible project gather, module registration, four adapted context test files,
ordinary value-dialog producers and exhaustive path-accessor facets. Rebased App
patches restore the entire current predecessor on inverse replay. Independent
review found a remaining production snapshot path access and a test include in
the wrong helper scope; both have exact replayed corrections and pass scoped
format checks. These source checks still do not establish compilation or native
behavior. RefreshContext has no production retry scheduler yet. A hidden editor
may have no acknowledged painted window, so a refresh must preserve the original
model and native-input fairness without fabricating geometry or occupying a
global semantic head indefinitely. Independent source review verified the 150
selected hashes and references for 14 context and 10 new leaf cases. Two included
test files now use ordinary comments without changing cases or assertions.
Production refresh scheduling and compiler/native qualification remain open.
The next private assembly selects 154 sources. Eleven Git-token, animation
constructor and cost/sound original-model patches replay forward and backward
with zero fuzz and exact bytes. Git dialogs retain their matching save token
through ordered writer acknowledgement. Cost and sound models expose immutable
originals with CPU-computed or indexed allocation declarations; their startup
producer, reader, update and final-release integration is still incomplete.
The additional modules are registered, but this assembly has not compiled or
run native tests.

Further editor review found a behavior-preservation risk: optional context
preparation adds six times the model declaration plus 1 MiB to every semantic
input job. This can reject edits that fit the previous admission limits.
Optional context must have admission and retry policy separate from semantic
input, without increasing limits. The existing read-only operation capture
already supports an unpainted editor through the actual original model and
installed-window scalar projection; it does not require fabricated terminal
acknowledgements. A separate failure risk remains: a panic in optional context
preparation currently classifies a completed semantic operation as a panicked
model. Regression fixtures for both boundaries are being prepared; no native
failure or correction has yet been qualified. Two actual-original Defaults
operation regressions now exercise the inherited admission plan and a test-only
panic at the optional phase after semantic completion. Their assertions include
original model, undo, cursor and identity preservation plus actual bank drain;
they remain unrun. A 156-source successor also adds Git CPU catalogue opening,
step edits and ordered acknowledgement fences. Its diagnostic compiler check
failed before reaching the client because the frozen transcript dependency
lacked the newer parser exports required by session conversion. All 2106
retained original hashes matched; the compiler and runner were reaped and both
disposable directories removed. The next private assembly adds the exact
transcript library source from the qualified regular-file-read component; its
manifest and request-evidence dependency already match that qualification.
The new diagnostic check uses 2108 frozen files and still cannot establish
whole-feature acceptance or native behavior.

The subsequent private source assembly selects 161 sources. Eleven exact
forward/inverse patches add cost/sound installers and replace cost capture,
identity, derivation metadata and published overlays with aliases of the same
CPU-admitted settings original. UI capture uses cached declarations and original
identity; deep price-table copies remain on the existing CPU owner. A narrow
successor adds the three model-source shutdown releases and preserves refused
originals. These are source integrations, not compiler or native-test results;
user edits, writer acknowledgements, sound consumers and startup publication
still require closure. The board Enter repair now includes three actual-original
input fixtures with 47 assertions, also unexecuted; the separate voice/control
board mutation path is not covered by those fixtures.

An additional unselected App/UI facet samples one shallow animation settings
descriptor before composition and carries that exact descriptor into pending
emission geometry. It exposes acknowledged originals only after the existing
matching terminal-emission acknowledgement, with layout, mode and source-tab
fences. Source-dependent scrolling and selection belong to that captured
descriptor. The renderer/producer integration and native acknowledgement tests
remain incomplete. Error chrome must retain a separately admitted CPU original;
copying a 4 KiB preview into the existing total 4096-byte metadata envelope would
exceed its allowance. The current metadata static assertion remains unchanged.
Independent source review found that composed and acknowledged animation
descriptors would survive the existing editor-only frame release. An unselected
successor explicitly releases both readers at the actual presentation-drain
boundary before CPU-bank retirement. The renderer successor now consumes the
same captured sources and scalars and retains CPU-produced error chrome through
a separate admitted original. Those source changes still need complete caller
integration and actual emitted/rejected/shutdown test execution.

Startup still has a distinct producer gap: system-sound and audio-device
discovery run synchronously while the startup dialog is active, before the
shared execution bank starts. Wrapping those raw results later does not move
their production or final failure destruction off the caller. Startup must
transfer admitted original sources from the existing I/O/CPU owners, preserve
execution shutdown on every startup failure, and avoid creating a second bank.
The read-only startup inventory pins 23 sources across 26 boundaries. The sound
catalogue's count and depth limits do not bound environment-supplied root paths,
name bytes, traversal work or temporary collections. The platform audio library
also allocates device collections before returning public iterators, so capping
the collected result afterward cannot establish a producer peak bound. These
specific allocation and early-failure ownership boundaries remain unresolved.
Acknowledged pane surfaces expose another presentation accounting boundary.
The current guarded buffer retains a shared storage declaration for two queued
frames and the diff base, while queue reservations release independently of
external buffer references. Multiple editor or board loans can therefore keep
distinct older buffers alive beyond that declaration. Clearing unused pane
caches does not bound active originals. A private actual-presenter regression
retains acknowledged buffers and checks refusal before another frame allocation;
it preserves all original production code and passes formatting, but has not
compiled or run. The retained-buffer lease, pre-copy admission and final-owner
CPU retirement remain required work, alongside the compositor copy boundary.
Debug-log export is still being integrated across its actual replay/live cache
producers. A private client dispatch successor now offers the whole decoded
event wrapper to the CPU cache owner before unpacking it, restores refused
originals at the FIFO front, and fences later events until publication. Its
exact patch replay and scoped formatter passed; compilation, native ordering
checks remain unverified. The private client lifecycle now configures export
with the existing filesystem tenant and notification, pumps normal completion,
and drains accepted exports before worker closure on every Result cleanup path.
A bounded deadline preserves the whole App, accepted writer and execution owner
in existing shutdown custody; combined filesystem/export errors retain both
causes. The private export worker is now sealed across cache producers, original
snapshot capture, CPU report preparation, ordered writes and status consumers.
An independent audit verified 37 source and patch hashes; nine changed-file
patches replay exactly and 14 sources pass scoped formatting. Nineteen new
native cases, including actual Root deadline custody and persistence readback,
are authored but unrun; full-client compilation remains outstanding.
Its report writer validates the opened handle before truncation, rejecting
non-regular files, FIFOs and symlinks while preserving private permissions.
Where parent-directory synchronization is unsupported, the acknowledgement
explicitly confirms saved file contents while leaving directory metadata
durability unconfirmed. Actual synchronization errors retain the request and
error without automatic replay. Location,
animation-text and create-board preparation plus the full animation source
migration also remain outstanding. A private CPU normalization stage now accepts
only already admitted candidates, preserves the exact candidate on failure,
and publishes independently retiring normalized settings. It reproduces the
existing bounded serialization and serde normalization semantics; its three
new cases are authored but unrun. Exact patch replay and scoped formatting
passed. The existing typed configuration family writer now has a private
animation payload carrying that retiring prepared owner, so queue admission
need not traverse or copy settings. Its adapter-required owned copy executes
on the existing I/O worker. One actual ordered-writer/readback case is authored
but unrun. A further private successor returns the exact prepared owner in a typed durable
animation receipt. Its save intent keeps distinct authored and committed source
versions, rejects foreign candidates and homes, applies only newer durable
versions, and treats duplicate acknowledgements idempotently. One additional
real-bank fence case and the updated writer readback case are authored but
unrun. Exact three-file patch replay and scoped formatting passed. A private App collector successor now handles the typed animation receipt and
prompt-intent variant, with distinct authored and committed source holders.
It reports unexpected receipts and quits without claiming a successful source
transition; write errors do not authorize rollback or replay. Its four patches
replay exactly and scoped formatting passes. A later collector successor
preserves the newer inference Settings-step input acknowledgements while adding
the same animation source holders. Private Root module registration and an
actual startup caller now route project reads and accepted migration through
the existing I/O tenant, then promote the original settings on CPU. This caller
has passed formatting and exact patch replay, but depends on the unsealed App
installer and failed-read fallback ownership. Startup publication, CPU edit
producers and render consumers remain incomplete.
Compilation and native collector tests are unrun, and the legacy raw settings
fields remain until those consumers move together. Preparation does not hide
preceding UI copies. Its private source adapter
now represents both the original startup settings and an independently admitted
prepared settings version, preserving the startup path owner and checked source
revision. Two new identity/refusal tests are authored but unrun; App, writer and
engine caller migration is still required.

The semantic queue inventory covers all 48 broadcast occurrences (46 actual
calls), 79 direct publication/helper expressions and nine allocation/recovery
builders. Broadcast receive currently deep-clones before filtering or encoder
admission, and full synchronization eagerly builds a vector of tree, replay and
metadata payloads. Producer pre-copy admission and receiver sharing must both
change; a wrapper charged after construction is insufficient. Normal lag
recovery does not reproduce every semantic reply, and final broadcast drain
does not repair lag (`ilium-worker-ipc-queue-inventory-879-1317/semantic`). Those
boundaries, opaque regex/VT phases and remaining pending matcher originals are
still open; neither physical retirement nor a passing component gate proves
semantic delivery or completion of the worker architecture.

