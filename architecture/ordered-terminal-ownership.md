## Ordered terminal ownership

Terminal viewports reserve configured toolbar, prompt and progress space before
input. Metadata content and expiry change visibility within those slots; outer
size, explicit settings and split changes remain geometry inputs.

The PTY owner orders bounded commands and output. It acquires parser mutation
ownership before changing native geometry, verifies the result and preserves the
parser on failure. Query replies complete before a following resize; output may
advance during an ordinary pending input, but replies cannot split that payload.
`PtyInput` receipts distinguish admission from delivery and exact prefixes from
unconfirmed writes. Async callers clone that lifetime-bound handle under brief
registry access and await outside shared tree/pane locks. Final mutations verify
the same runtime again.

Screen presentation uses a nonblocking read and a consistent retained frame
captured immediately before native resize. Ordinary output does not clone a
full fallback screen. Automated readiness and input use current-only reads;
parser contention cannot authorize input from retained text. Paste-mode and
Text Trigger reads await screen/status changes outside registry locks with a
bounded wait and a session identity fence. A missed trigger chunk marks its
shadow for authoritative full-screen resynchronization before further scanning.

A hidden client parser can be discarded under pressure only when it has no
accepted input awaiting its parser barrier. Otherwise its negotiated terminal
state and input ordering remain owned until the barrier completes. A later
redisplay rebuilds discarded output from the authoritative journal. Pending
visible-pane output rotates among split panes while preserving each pane's
order and never crossing a lifecycle event.

During connection lag repair, direct replies can retain the same bounded
storage required to build the repair. The connection writer drains those
replies while admission is pending, then rebuilds the repair using the latest
delivery watermarks. It does not reserve the whole session from the smaller
visible-pane recovery pool.
For a visible selection, the server sends each current screen preview before
waiting for any pane's history replay admission. Previews do not advance the
ordered output watermark; the following replay still establishes history.

A terminal failure closes admission, settles active receipts and retains native
control/writer custody until session close. The existing server output forwarder
also observes owner status so failures surface without another keypress, while
already-published bytes remain available. Every worker has a bounded supervisor
slot and a retained join ticket; timeout reports pending ownership, never a false
join. An uninterruptible native resize remains an explicit hard-deadline limit.

Queued prompts persist an attempt fence before body or Enter. An uncertain
attempt retains authored text and blocks automatic replay; successful recurring
entries rotate with a fresh unattempted state. Auto-answer permits at most one
retry, only for proven zero delivery with the same process, dialog and settings.

Snapshot restore starts up to four independent pane launches within the
existing admitted recovery future. Repository custody still serializes launches
sharing a repository; launch directories are interleaved before lane assignment
to prevent a same-directory backlog from taking every lane ahead of another
directory. More than four blocked directories, or different directories in one
blocked repository, can still occupy every lane. Duplicate pane IDs fall back
to serial handling. The temporary directory grouping takes a bounded storage
reservation and falls back to saved order when that reservation is unavailable.
Progress monitors
and scheduled input are restored after all launch attempts settle. Cancellation
retains the recovery future's existing retirement owner.

Native spawn admission serializes the short attempt to acquire its combined
execution credits and workspace fence. The admission lock is released before
the native spawn executes; repository and workspace custody still govern that
execution. Contended attempts yield after returning partial credits, avoiding
an executor spin while another owner makes progress.

