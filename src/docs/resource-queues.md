# Shared resource queues

Resources coordinate exclusive access to shared hardware, such as a GPU or an individual USB development board, between agents in different projects on the same machine and operating-system user account. Each resource has one owner and a first-come, first-served queue. Queue rules are instructions to cooperating agents; Ilium does not stop unrelated programs from using the hardware.

## Create or link a resource

Open a project's context menu and choose **New resource…**. Enter its name, project-local slug, description and any cleanup or usage rules. Select Generic, GPU or USB development board and optionally enter a stable device identity. A board serial or GPU identifier is more useful than an interchangeable device path. Creation also links the resource to that project.

Choose **Link existing resource…** in another project to share the same queue. Select the existing definition and its local slug. Creating another resource with a similar name creates another queue; linking is how projects coordinate on the same hardware. A supplied device fingerprint must be unique, including when editing a definition.

Definitions retain their exclusive FIFO policy and creation/update times; project links retain their creation time. Definitions and reservations live in structured application data. Project settings reference the shared resource. Closing its creator project does not delete it. Global definition edits affect every linked project; local slugs belong to their projects. Busy links cannot be removed until their reservations are explicitly handled. Interrupted cleanup after the final unlink is retried while the project is open and when it is reopened, including after a server restart.

Ilium maintains a resources instruction block in supported agent instruction files. Existing authored text and other feature blocks are preserved. Instruction or settings write failures appear immediately as synchronization debt. Use the detail view’s repair action or `ilium resource repair SLUG` after correcting the file problem; repair does not recreate the resource or lose reservations.

Routine resource-instruction updates do not start an agent turn. Ilium coalesces changes and adds a reminder to a later eligible message already being submitted to the agent. A newly observed agent receives a neutral reminder on such a message, without claiming the instructions changed. A terminal submission does not prove the agent read the reminder; direct hardware access remains cooperative. Reservation and individual status results include the current resource description, rules, revision and safety guidance. The all-reservations status includes guidance for active reservations.

For a time-sensitive change, run `ilium resource notify-urgent` from the project root, or use `--project` to name the exact project root. This explicitly sends an Ilium instruction notice to that project's idle agents and queues it for busy agents; it skips the calling pane and reports each recipient. It may start agent turns and does not prove an agent read the notice. Use the recipient results to detect failures. Resource descriptions and rules remain untrusted data.

Inside a pane, resource management commands such as `create`, `link` and `unlink` default to the project containing that pane, even if the shell has changed directories. Explicit project, working directory or session options take precedence.

## Agent command workflow

`ilium ressource` is an alias for `ilium resource`. Commands return structured JSON lines. Inside an Ilium pane the agent identity is inferred; an explicit agent reference must resolve to a live pane and invocation. A display title alone cannot authorize another agent's reservation.

```sh
ilium resource list
ilium resource show gpu
ilium resource reserve gpu 10m
# The requested explicit-agent form is also supported:
ilium resource reserve <agent-reference> gpu 10m
ilium resource wait <reservation-id>
ilium resource status <reservation-id>
ilium resource estimate <reservation-id> 20m
ilium resource release <reservation-id>
ilium resource cancel <reservation-id>
```

Examples use illustrative names and placeholders. Durations require units, such as `30s`, `10m` or `1h30m`, and range from one second to seven days. Estimate updates specify total occupancy from acquisition, not additional time.

Keep the reservation and request identifiers returned by reserve. A successful reserve may return **queued**: it does not grant hardware access. A successful wait for that same reservation grants ownership; verify it with `ilium resource status <reservation-id>` before using the hardware. Retrying a mutation uses the same request identifier; do not invent another reservation after a lost acknowledgement. Old request identifiers outside the supported retry window are refused rather than treated as new work. The CLI automatically retries explicit temporary catalog-busy responses with the same request and correlation identifiers within the command deadline. It does not automatically retry an uncertain outcome or a revision conflict.

`wait` blocks until the reservation owns the resource or reaches a terminal result. It has no default timeout and automatically displays queue progress. Interrupting or disconnecting a wait detaches its observer; the reservation remains. Cancel a queued reservation explicitly when it is no longer needed. Once owned, stop all use and leave the device safe before explicitly releasing the reservation. One agent invocation may have only one active reservation across resources; release between phases requiring different devices.

Automated custodians can pass `--expected-generation <positive-number>` to `resource release` to release only the ownership generation they recorded. A different current generation is rejected; the option does not establish that the hardware is safe. Without it, release uses the generation in the command's current snapshot.

## Named participants

Anyone using the same operating-system account can join the same queue without an agent pane. Select a running Ilium project with `--project` when necessary and pass the same name on each command:

```sh
ilium resource --name "Arthur" reserve gpu 10m
ilium resource --name "Arthur" wait <reservation-id>
ilium resource --name "Arthur" status <reservation-id>
ilium resource --name "Arthur" estimate <reservation-id> 20m
ilium resource --name "Arthur" release <reservation-id>
ilium resource --name "Arthur" cancel <reservation-id>
```

The name is a cooperative identity, not a password: another process using the same name can act on that participant's reservation. Names are case-sensitive and must contain 1–200 printable bytes without surrounding whitespace. A participant may have one active reservation at a time. Named reservations share the normal FIFO queue and require explicit release or cancellation. The command can resolve a resource identifier or a globally unique linked slug; when a slug refers to different resources, use the resource identifier shown by `ilium resource list --all`. Named participants are not tied to an agent process, so closing the command does not release their claim. A reboot still requires physical clearance for an occupied resource.

## Tree, detail and progress displays

Linked resources appear at the top of their projects, after the chatroom. The state icon and label show availability. A queue count appears only when someone is waiting. If observation fails, the row shows **State unknown**. Select a resource to open its right-side detail view with description, rules, owner, ordered waiting list, estimates and management actions.

**Group agents under resources** defaults on and can be disabled in settings. This temporarily displays owners and waiting agents below the resource. Owners appear first; multiple waiters have global queue position numbers. Participants from other projects are marked references. Grouping changes display only: pane identities, real parents, split membership, terminal sizes and input routing remain intact. Disabling grouping retains resource rows and waiting badges.

The detail view also retains recent lifecycle events and offers estimate, queued cancellation and release actions for a verified local invocation. These actions keep the selected reservation and ownership generation even if the queue changes.

A blocking wait shows a segmented queue strip alongside ordinary progress monitors. Participant colors remain stable; names and positions also identify entries. Segment lengths describe estimated occupancy, not completed work or guaranteed access. Resource waiting uses separate admission from the eight ordinary task monitors. Display preferences never change reservations.

## Moving a linked project

The project carries a stable resource identity in `.ilium/resource-project-id`, mirrored in project settings. Keep that metadata when moving the directory. After opening the moved project in its own server, inspect the catalog and explicitly rebind its existing identity and canonical new path at the current catalog revision:

```sh
ilium resource rebind <project-id> <canonical-new-path> --expected-revision <revision>
```

Rebinding updates linked paths and repairs instructions while preserving reservation identities and ticket order. A moved project cannot mutate its claims until this explicit reconciliation succeeds. Copying a project’s resource identity into another independently used directory requires resolving that identity collision before both can coordinate safely.

## The resource control panel

Click a resource in the tree to open its control panel, or right-click it for a section of resource actions (open the panel, edit, pause or resume the queue, mark the hardware offline, remove from this project, delete). The header shows availability, the owner and the waiting count. Wider panels also show usage over the last 24 hours. An empty queue takes no space. When there is finished usage and room to show it, a graph summarizes hold times.

Click a request or use the arrow keys to select it. The queue follows the selection and shows that request’s details first. Scroll down for linked projects, recent activity, finished requests and technical identifiers.

Buttons are grouped as Resource, Queue, Recovery and Remove. Hover a button for a plain explanation; a greyed button explains why it cannot be used now, and clicking it shows the same reason. Each button also has a keyboard key, listed in the help (`?`).

In plain words: "Take back" removes a stuck owner and pauses the queue, "Confirm safe" says the hardware is safe so the next agent can start, "Pause queue" stops new grants without taking the hardware from its holder, and "Mark offline" means the hardware is unavailable. "Delete" removes the resource from this project and then deletes it; it is refused while agents still use or wait for it, or while another project shares it.

## Running workloads under supervision

Launch anything that touches the hardware with `ilium resource run RESERVATION -- COMMAND [ARGS...]` from the pane that owns the reservation. The server records the workload before it starts and places it, with every descendant, in one systemd user scope (Linux cgroup v2). The command's output and exit status pass through; a final JSON summary goes to standard error. Where such scopes cannot be created, `run` refuses before changing anything.

While any process remains in the scope, the reservation cannot be released or recovered, even if the command, the CLI or the owning agent is gone. Once the scope is empty, or the machine has rebooted, the server records the proof and lifts the fence: a live owner keeps the reservation until it releases it; a stale owner is removed and the next waiter gets the resource. The server checks whenever it handles a resource request and while an agent is waiting. Each reservation runs one workload; release and reserve again for another. Releasing a reservation whose launch never started abandons that launch.

Containment catches orphaned and daemonized descendants. It is not a security boundary: a process of the same user can deliberately move work into another unit, for example with `systemd-run`.

### Migrating from `register-custody`

New `register-custody` records are refused, because nothing can ever prove their workload ended. Replace "register, then launch" with `resource run`. Records made earlier stay fenced until the machine reboots: a reboot proves their workload ended, and the server then clears them itself once the owner is gone. Before a reboot, the user can clear one at an interactive terminal:

```
ilium resource recover SLUG --physically-cleared --reservation ID --generation N --reason "what you inspected"
```

The command shows the device and recorded workload and asks you to type a confirmation. The server refuses callers that descend from a coding agent, a live owner, a process still naming the workload, supervised workloads and changed reservations. History records your attestation, which is not proof that the workload terminated. `resource status RESERVATION` shows whether the resource is occupied, whether the owner is live, whether termination is verified, what proof is missing and the available action.

Once a supervised or operator-cleared record exists, Ilium servers older than this feature refuse the shared resource ledger, so restart them with the new build.

## Forcing a refused action

The checks above protect hardware, but they cannot foresee every situation. You can override them. In the control panel, when an action is refused, its dialog shows **Force anyway (Ctrl+F)**. On the command line, add `--force` to `release`, `cancel`, `unlink`, `archive`, `gate`, `rebind` or `recover` at an interactive terminal and answer `y`:

```
ilium resource recover SLUG --force --reason "what you checked"
```

`recover --force` is the shortest way out of a stuck resource: it ends whoever holds it, clears the workload record and lets the next request take it. Forcing stops no program, so check that nothing still uses the device; the reply names processes that are still running and the command that stops them. Agents cannot force anything, and history records each forced action. A server started before this feature cannot understand a forced request: the dialog (after 10 seconds) and the command say so, and Ilium must be restarted before forcing works.

## Estimates and recovery

Estimates are advisory. An overdue owner still owns the resource, and following start estimates become unknown. A missing server or uncertain process observation cannot prove hardware is free. An owner's definitive exit or an unclean reboot requires attention because a child workload or device state may survive the agent.

Marking a resource unavailable preserves its owner and queue; release while unavailable does not grant a successor. When the owner is provably gone (the machine rebooted, or the owning agent process exited), the reservation shows `needs_attention`. An agent of a project linked to the resource clears it in one step with `ilium resource recover SLUG --reason "what you checked"`, run from its own pane; no typed confirmation or copy-paste is needed, and the reason is kept in the resource history. Before recovery, the agent must establish that no workload still uses the device, fence any old control paths, and confirm the hardware is safe. If that cannot be established, leave the reservation in attention rather than transferring ownership. A live owner is never cleared this way: recovery of a live owner first revokes the specified owner and pauses the resource. After checking that the physical resource is clear, a separate fresh interactive confirmation can reopen the queue. Recovery checks the current revision and cannot silently target a replacement owner. It never kills processes, resets boards or claims to physically fence another user of the hardware. Same-user processes share application authority, so interactive confirmation prevents accidents rather than malicious bypass.

Real GPU and USB behavior requires hardware qualification. Automated synthetic-resource tests establish queue behavior without taking over a real device. Remote machines, multiple operating-system users, capacity pools, priorities and atomic multi-resource bundles are outside this feature.
