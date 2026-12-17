# Agent monitoring

Ilium watches every terminal pane for an AI coding agent, works out which agent it is and what that agent is doing, and shows the answer in the project tree. This page explains detection, status indicators, the Normal, Attention and Custom display modes, goals and progress monitors, and recovery when an agent stops. Detection is read-only: Ilium observes processes and the visible screen and never controls the agent.

Contents:

- [How detection works](#how-detection-works)
- [Supported agent CLIs](#supported-agent-clis)
- [The three icon slots in the tree](#the-three-icon-slots-in-the-tree)
- [Status indicators and their defaults](#status-indicators-and-their-defaults)
- [Display modes](#display-modes)
- [Custom status rules](#custom-status-rules)
- [The `/goal` badge](#the-goal-badge)
- [Progress monitors and progress displays](#progress-monitors-and-progress-displays)
- [Reserved terminal space](#reserved-terminal-space)
- [The Agent Monitoring settings tab](#the-agent-monitoring-settings-tab)
- [Last prompt banner and agent toolbar](#last-prompt-banner-and-agent-toolbar)
- [Recover work after an agent stops](#recover-work-after-an-agent-stops)
- [The stats dot and session statistics](#the-stats-dot-and-session-statistics)
- [Agent usage](#agent-usage)
- [Configuration reference](#configuration-reference)
- [Troubleshooting](#troubleshooting)

Related pages: [Agent cost](agent-cost.md), [Notifications](notifications.md), [Session recovery](session-recovery.md), [Automation](automation.md), [Settings](settings.md).

## How detection works

Detection combines two independent signals.

1. **Identity from the process tree.** The server walks the process tree below each pane's shell and looks for a process whose name contains a known substring (`claude`, `codex`, `agy`, and the generic entries `opencode` and `aider`). A match makes the pane an agent pane. Identity does not depend on what is printed on screen, so a changed splash banner cannot break it. Ilium also records the matched process, its start time and how deep in the tree it sits, so a reused operating-system process ID cannot inherit the previous agent's state.
2. **Activity from the rendered screen.** The visible character grid of the pane is classified as working, waiting for approval, waiting for background workers, or idle. A process name cannot tell you whether the agent is mid-turn, so this part has to read the screen.

Further rules:

- One idle sample straight after an active turn is provisional. Ilium keeps the active state, schedules a quick recheck, and marks the turn as finished (unread) only after a second consecutive idle sample from the same process.
- For Claude Code, the latest recognised completed-turn summary is a boundary: earlier working and background-wait lines belong to the previous turn. Live activity requires the provider’s spinner, activity label and elapsed-time row; configurable footer text below the composer does not count as activity.
- Goal state is read from the provider's own status row and is independent of current activity.
- Unread completion clears when you open the pane, submit new terminal input, or the agent starts working again. Opening the pane clears the bell for every attached client.
- Ilium can answer known one-time interstitial dialogs for you. Currently this is Claude Code's "resume full session" prompt, answered with one keystroke per agent process. It is on by default (`auto_answer_interstitial_prompts` under `[detection]`).

### Polling cadence

Detection is adaptive rather than fixed.

| Pane state | Default check interval | Setting |
| --- | --- | --- |
| Working or waiting for approval | 10 seconds | `working_poll_seconds` |
| Idle or finished agent | 15 seconds (or `idle_poll_seconds` if lower) | `idle_poll_seconds` |
| Plain shell | 45 seconds | `idle_poll_seconds` |

A pane you are not viewing that holds an idle or finished agent is also rechecked about one second after it prints new output, at most once every five seconds. An agent that starts a turn by itself (a goal continuation, a queued or scheduled prompt, a background-task notification) therefore shows its activity spinner within a couple of seconds instead of waiting for the idle check. Plain shells keep the idle interval.

Both values are whole seconds, are applied to a running server within moments of saving, and are clamped to a minimum of 500 ms (a value of `0` means 500 ms). They are detection checks only. They do not change how fast an agent works and are unrelated to progress-monitor polling.

### When an activity check is stale

A yellow caution replaces the activity spinner or bell when Ilium has not successfully checked that agent state, or when the last check is older than three check intervals (at least 30 seconds). Hover the activity slot to see the check age and freshness limit. The last known activity, unread completion and goal remain recorded; a stale check does not mean the agent has finished. A successful check clears the warning. Reopening or reconnecting does not make old evidence fresh.

Background checks include panes you have not opened. A busy terminal parser or oversized screen delays only that pane’s observation; its retained display frame is not treated as a new check.

### Custom agent signatures

Add your own agent CLI under **Settings -> Agent Monitoring -> Custom agent signatures**, or in `config.toml`:

```toml
[detection]
working_poll_seconds = 10
idle_poll_seconds = 45

[[detection.custom_signatures]]
process_name = "myagent"
agent_class = "other"
```

- `process_name` is a lowercase substring matched against process names. It is trimmed and lowercased on save, and must not be empty. It does not match prompts, command output or arbitrary command-line arguments.
- `agent_class` is one of `claude`, `codex`, `antigravity` or `other`. `other` shows the generic agent identity and carries the matched process name.
- Matching only classifies a process that is already running. Adding a signature does not install or launch anything.
- A custom signature gives identity and a running or idle state. It has no declared transcript contract, so features that need a provider transcript (history-file path, session statistics, resume) are not offered for it.
- Keep signatures non-overlapping. This page makes no promise about precedence between overlapping substrings.

## Supported agent CLIs

| CLI | Launch name | Identity | Resume on restore | Session conversion | History-file path | Cost and stats |
| --- | --- | --- | --- | --- | --- | --- |
| Claude Code | `claude` | Yes | `claude --resume <id>` | Yes (to Codex) | Yes | Yes |
| Codex | `codex` | Yes | `codex resume <id>` | Yes (to Claude Code) | Yes | Yes |
| Antigravity | `agy` | Yes | `agy --conversation <id>` | No | No (SQLite store) | No |
| OpenCode, Aider | `opencode`, `aider` | Generic identity only | No | No | No | No |
| Custom signature | any | As configured | No | No | No | No |

`ilium new-pane --worktree` accepts exactly one built-in agent command: `claude`, `codex` or `agy`. See [Worktrees](worktrees.md).

## The three icon slots in the tree

Every pane row has three icon slots before its title.

| Slot | Shows |
| --- | --- |
| Identity | Which agent runs here (or a plain terminal, editor or board) |
| Objective | The agent's `/goal`, a monitored task, or a scheduled input |
| Now | What the agent is doing this moment |

With **Settings -> Agent Monitoring -> Model icons** on, the identity slot shows the session's selected model icon instead of the provider icon. The setting is off by default (`[ui].agent_tree_model_icons`), and models without an icon fall back to the provider icon.

Identity renders as an icon by default. In **Settings -> User Interface** you can choose full name, one letter, the configured icon, or no identifier. Every glyph below is configurable in **Settings -> Icons** and under `[ui]` in `config.toml`.

Hover any row to see a popover with the meaning and a grey "why" line giving the rule that selected the icon and the evidence observed.

## Status indicators and their defaults

### Identity

| Default glyph | Meaning |
| --- | --- |
| crab | Claude Code |
| turtle | Codex |
| atom | Antigravity |
| robot | Any other detected agent |
| desktop | Plain terminal with no agent |
| memo / chart | Editor / board pane |

### Objective slot

| Default glyph | Meaning |
| --- | --- |
| target | `/goal` active |
| pause | `/goal` paused |
| construction | `/goal` blocked |
| hourglass | `/goal` stopped by a usage limit |
| chequered flag | `/goal` reached |
| Braille bar (cyan, yellow when degraded) | A monitored task's progress, in twelve percentage buckets |
| circle | Task registered but not started |
| green tick | Task done |
| red cross | Task failed |
| warning sign | Task observation lost by its monitor |
| alarm clock | A scheduled input is pending |

### Now slot

| Default glyph | Meaning |
| --- | --- |
| animated Braille spinner | Agent is working (90 ms frames) |
| animated clock | Agent waits for background agents or tasks it started |
| raised hand (bold) | Agent waits for your approval |
| cyclone | Turn is over, but a background shell or task it started is still running |
| zzz | Agent is idle and parked on a live progress monitor: not finished, no bell |
| bell (pulsing) | Agent finished a turn you have not seen |
| dot | Idle at its prompt, nothing running or unread |
| lifebuoy | Agent unavailable (exited or lost terminal ownership) |
| angular Braille loop | Ordinary terminal whose visible grid changed, or received your key input, within the last 60 seconds |

Notes:

- Task icons are bold while unread and dim once seen.
- Motion level **Off** (Settings -> User Interface) freezes activity animation without stopping any agent.
- Plain-terminal activity is event-driven, not polled. The angular loop runs at normal speed for five seconds, slows to one frame per 500 ms until 60 seconds, then disappears. An idle terminal does no screen checks or animation work.
- The `Settings -> Agent Monitoring` tab has one icon row per status above, so each can be changed independently.

### Task progress frames

A monitored task's progress icon is drawn from a family of frames. **Settings -> Agent Monitoring -> Progress fill style** offers Braille, Blocks, Moons and Quarters. For a custom family set `[ui].task_progress_frames` to a list of 2 to 13 printable frames, all one cell wide or all two cells wide.

## Display modes

**Settings -> Agent Monitoring -> Display mode** (`[ui].agent_monitoring_mode`, `"normal"`, `"attention"` or `"custom"`; default `normal`).

- **Normal** shows the objective and now slots side by side.
- **Attention** shows one status icon: the highest-priority signal. Agent identity stays separate. The underlying evidence is unchanged, so a paused goal that is also waiting for approval is still paused; Attention just shows the approval.
- **Custom** shows one status icon chosen by your own ordered rules; the first matching rule wins and nothing else is shown in that slot. Rules, conditions, the shipped defaults and the editor are documented in [Custom status icons](custom-status-icons.md). Custom is a client-side mode: it is not a plugin display mode, so the agent-detect plugin's Attention filter does not apply to it.

  **Settings -> Agent Monitoring -> Blocking errors in Custom mode** (`[ui].blocking_error_display`, `"rules-only"`, `"overlay"` or `"second-icon"`; default `rules-only`) chooses how a retained blocking error appears in Custom mode. *Rules only* draws nothing extra: the shipped "Blocking error" rule and the `blocking-error` and `session-error` conditions decide, so rule order applies. *Overlay* paints the yellow caution triangle over the rule's icon regardless of order. *Second icon* keeps the rule's icon and adds a one-cell error slot to its right, with a tooltip and click target. A session-wide error marks only the session row, not every pane. The setting has no effect in Normal or Attention mode.

Attention priority, highest first:

1. Waiting for approval.
2. Task monitor failed (and the task has no terminal result).
3. Task error.
4. A non-active goal: paused, blocked, usage-limited or reached.
5. Successful task whose result is unread.
6. Unread completed turn.

An active goal does not claim the Attention slot. A terminal task error remains visible after acknowledgement; successful task and turn completion do not.

When nothing in that list applies and the agent is simply working, Attention would otherwise be blank. **Attention running indicator** (`[ui].attention_running_indicator`) chooses what to show:

| Value | Label | Appearance |
| --- | --- | --- |
| `off` | Off | Nothing; a working agent looks like a quiet one |
| `icon` (default) | Working icon | The configurable Working icon, animated as in Normal mode |
| `spinner` | Spinner | A Braille spinner |
| `pulsing_dot` | Pulsing dot | A dot breathing between bright and dim |
| `steady_dot` | Steady dot | A steady dim dot, no motion |
| `title_accent` | Title accent | No glyph; the title takes an accent colour and italics |

Normal mode ignores this setting and always shows the working animation.

## Custom status rules

This is the short version; the full condition list, default rules, icon kinds, editor keys and troubleshooting are on the [Custom status icons](custom-status-icons.md) page.

Select **Custom** in Agent Monitoring and open **Configure custom icons** to choose the status shown beside each agent. Custom displays one status icon, separate from the agent identity. Rules are global and are saved as you edit them; they apply to all projects.

Rules are evaluated from top to bottom. The first enabled rule whose conditions match supplies the icon, so move a more specific rule above a broader one. Within a rule, NOT applies to one condition and AND binds more tightly than OR: `A OR B AND C` means `A OR (B AND C)`. A condition whose evidence is unavailable is unknown, not false; negating it does not make it match. The supplied defaults start with an independently designed set of rules. Reset restores those defaults after confirmation.

Conditions can use detected agent and goal states, progress monitor and attention information, and other available pane facts. A screen regular expression can match text currently visible in the pane; it does not search scrollback. The server evaluates patterns against the visible screen and sends match results, not the screen text, for these observations. Rules accept up to 16 distinct screen patterns of at most 256 characters each. Invalid patterns cannot be saved. If the screen cannot be observed or exceeds the observation limit, the result is unknown until it can be observed again.

For panes with multiple monitors, the selected monitored task and progress conditions refer to Ilium's representative monitor. Separate **any monitored task** and **any monitor has failed** conditions inspect all registered monitors; they are false when there are none. Conditions joined with AND are independent: two separate **any** conditions can be satisfied by different monitors.

Each rule can select a static symbol, a Braille animation, an animation made from symbol frames, or frames driven by monitored progress. Colour and bold or dim styling are configurable. The application's motion setting also controls animated rule visuals. The editor offers Live tree and Demo tree previews; the latter uses example states and synthetic screen text rather than your agents. Screen regexp results in the demo therefore reflect those examples, while the Live tree uses the actual visible screens. If no rule matches, the default rules configuration leaves the custom status slot empty.

## The `/goal` badge

Claude Code and Codex support a long-term `/goal`. Ilium reads the provider's own status row and maps it to the objective slot: active, paused, blocked, usage-limited or reached. Key points:

- The badge reports observed state. Ilium does not set, pause, resume or complete goals and never touches an agent's `/goal`.
- Goal state is independent of current activity: an active goal can sit beside an idle agent. Goal "reached" is not proof that every background task succeeded.
- A blocked goal is not inferred from error-looking terminal text, and is separate from approval requests and task failures.
- A progress monitor's result message never pauses, resumes or otherwise changes the agent's goal.
- Each of the five goal states has its own icon row in Settings -> Agent Monitoring.

When a current goal is known, the last-prompt banner offers **Prompt** and **Goal** tabs. Click a tab or use the configured leader followed by `G` to switch the focused pane. The toolbar's flag opens goal details: hover for a preview, click to pin or unpin it, or use the leader followed by `U`. A pinned view accepts arrow keys, Page Up/Down, Home, End and Escape while focused; click outside it to return keyboard focus to the terminal. Scroll the view to read long objectives. These shortcuts can be remapped in Keyboard settings.

The goal tab and toolbar flag have separate switches in User Interface settings. They are enabled by default. If Ilium cannot recover text for the current session, it says so; a temporarily unavailable provider may leave the last known text marked stale. Goal text is read locally and is not sent to a model by this feature. Claude lifecycle state comes from the visible agent status; accepted main-session goal commands can provide its text. Codex goal details come from its verified thread's local goal state when safe access is available; the screen-derived goal indicator remains available otherwise.

To bound local memory use, an individual Claude transcript record larger than 8 MiB is treated as unavailable; Ilium does not display a truncated objective as if it were complete. After an oversized Claude record, later verified goal commands can restore the text. A Codex objective larger than 1 MiB is likewise treated as unavailable rather than truncated.

On 64-bit Linux with comparable process handles, Ilium checks the running agent's process identity, home and provider configuration directory before reading goal details. For Claude Code 2.1.312, a verified session record bound to a socket owned by that process can establish the current session even when its transcript is not open. Otherwise, Ilium requires an unambiguous verified main transcript held open by the agent. A custom provider directory can be read when the agent's session has also been verified. Where the process identity, environment, transcript ownership or session binding cannot be verified, goal text is unavailable and the existing screen-derived indicator remains available.

## Progress monitors and progress displays

A *task* is a long-running job that an agent registered with the `ilium progress` command from inside its pane. The detached Ilium server, not the agent, then runs a small probe command on a timer and shows the result as a footer on the pane and an icon in the tree.

```sh
ilium progress check --command '/abs/path/to/probe.sh'
ilium progress set   --command '/abs/path/to/probe.sh' --interval-seconds 5
ilium progress status
ilium progress clear --monitor-id 12
```

| Subcommand | Purpose |
| --- | --- |
| `check --command <cmd>` | Run and validate one probe through the server without installing it |
| `set --command <cmd> [--interval-seconds <n>]` | Validate, then atomically start or replace this pane's monitor; waits for a server acknowledgement with the monitor ID and first report. Default interval 1 second |
| `status` | Print the current registration, latest report and monitor health |
| `clear [--monitor-id <id>]` | Stop the monitor and clear retained progress; the ID fences the call so a stale agent cannot clear a newer monitor |

Every operation prints exactly one JSONL record. The probe must print exactly one JSON object with:

| Field | Meaning |
| --- | --- |
| `job_id` | Stable non-empty identifier |
| `status` | `not-started-yet`, `running`, `error` or `done` |
| `percent` | Finite number from 0 to 100 |
| `message` | One-line description, always shown in the footer |
| `details` | Optional multi-line text (at most 8 KiB), shown in a tooltip when the pointer rests on the footer |
| `error` | Required when `status` is `error` |

Important rules for the probe:

- It runs from the server's working directory (the project root), not the pane's current directory, and without your shell aliases. Use absolute paths.
- It is started as a new process every tick, so keep it cheap; raise `--interval-seconds` if it is not.
- Task `error` (the job failed) is kept distinct from monitor failure (Ilium could not observe it).
- Final results are persisted. The server delivers a result to the agent only when it sees a clean agent prompt.
- An idle agent waiting on a live monitor is shown as parked, and no "finished" bell is raised for it.

The agent-side instructions that teach agents to use this (and the project chatroom) can be installed from the guided setup; see [Automation](automation.md).

### Progress display settings

All under **Settings -> Agent Monitoring**.

| Setting | Config key | Default | Notes |
| --- | --- | --- | --- |
| Progress monitor | `[ui].progress_monitor_enabled` | On | Off stops observation and rejects new registrations. Shell access and already-recorded results are unchanged. Live-toggleable |
| Progress footer lines | `[ui].progress_max_lines` | 4 | 1 to 20 task-detail rows below the status and percentage line |
| Hide completed progress after | `[ui].completed_progress_hide_after_seconds` | 60 | Steps of 30 seconds; `0` = Never |
| Progress fill style | `[ui].task_progress_frames` | Braille | Braille, Blocks, Moons, Quarters or custom |

The completion timer starts at the server’s final observation. Reconnecting does not reset it. Hiding a result leaves error details, unread indicators, retained results and queued notifications untouched.

## Terminal space

An empty prompt banner or progress footer takes no rows when you open a pane. A prompt or active goal opens the banner immediately. A monitor or a resource wait opens the footer immediately. Each strip keeps its space for 30 seconds after its last content disappears, so a short gap between tasks does not resize the terminal twice. New content cancels the pending collapse. Closing the banner yourself or switching a display off frees the space immediately. The agent toolbar has its own row.

To reclaim or change the space, turn a display off or lower its row limit in Settings. The child can still be resized by explicit settings changes, split changes and resizing the outer terminal. Editors and boards reserve no terminal metadata space, and tiny panes keep at least one terminal cell where physically possible.

## The Agent Monitoring settings tab

| Row | What it does |
| --- | --- |
| Display mode | Normal, Attention or Custom status rules |
| Attention running indicator | What a quietly working agent shows in Attention mode |
| Working poll interval | Seconds between checks while working or awaiting approval |
| Idle poll interval | Seconds between checks while idle |
| Custom agent signatures | Add, edit or remove process-name rules |
| Progress monitor | Master switch for monitors |
| Progress footer lines | Row limit of the footer |
| Hide completed progress after | Footer expiry |
| Progress fill style | Frame family |
| Status icons | One row per status listed above |

Every row has an in-app help topic (open it from the row).

## Last prompt banner and agent toolbar

Two optional per-pane displays sit above a detected agent's terminal.

When **Section frames** (`[ui].section_frames_enabled`, default on) is on, rounded rules joined to the pane border separate the toolbar, the prompt banner (which sits behind a quote gutter with side padding) and the progress footer (an eighth-block gauge, right-aligned percentage and a dotted detail gutter). Each rule uses one extra row, shown only while its section has content. Turning frames off removes the rules and returns their rows to the terminal.

- **Last prompt banner** (`[ui].last_prompt_enabled`, default on). Shows the last prompt Ilium could reconstruct exactly as submitted to the agent. If later input cannot be recognised, the banner keeps the last captured prompt rather than guessing. **Last prompt banner lines** (`[ui].last_prompt_max_lines`, 1 to 20, default 4) fixes how many rows are reserved; longer prompts wrap and keep their beginning and end.
  A mini toolbar in the banner's bottom-right corner offers: ▲ / ▼ to step through the prompts submitted in this pane since the client attached (a button disappears, leaving a blank slot, at the oldest or newest prompt), a copy button, **+** to open a dialog with the full prompt text (it has its own Copy button; Esc closes it) and ✕ to hide the banner for this agent only. While hidden for an agent but still enabled in Settings, the agent toolbar shows a ❯ button that brings the banner back. The hidden state is not saved across client restarts.
- **Agent toolbar** (`[ui].agent_toolbar_enabled`, default on). Action buttons above detected agents (for example compact, clear, model, effort, stop, copy screen, Smart Copy, copy last message; which appear depends on the agent). Hide or reopen it from the pane's icon or the right-click menu (**Hide agent toolbar** / **Show agent toolbar**). **Agent toolbar labels** adds text after the icons.

## Recover work after an agent stops

When a detected Claude or Codex process exits or loses terminal ownership, the pane keeps its agent identity and shows an **unavailable** indicator. Hover for the reason. Ilium names an exit cause only when it has a matching process receipt; a missing nested process is never turned into an invented cause.

### Copy what you need

Right-click the terminal pane. The menu offers:

| Item | What it copies |
| --- | --- |
| Copy last submitted prompt | The exact last prompt, keeping line breaks and trailing spaces |
| Copy selection | The current selection |
| Copy line to clipboard | The line under the pointer |
| Copy visible terminal to clipboard | The visible screen |
| Copy full terminal history | The whole scrollback |
| Copy path to history file | The verified absolute path to the agent's JSONL transcript |

Details:

1. If terminal-owned editing made the latest prompt uncertain, the menu says so and offers any **previous exact prompt** separately.
2. The history-file path is offered only for Claude Code and Codex, and only when Ilium has verified the transcript's embedded identity and launch directory. Antigravity stores conversations in SQLite and custom signatures have no transcript contract, so neither offers a path.
3. If transcript discovery reaches its safety limit, the menu warns that the path is unavailable. Screen, selection and prompt copying still work. Ilium never offers an unverified path.
4. Scrolling and selection stay local to Ilium even if the stopped agent left mouse tracking on.

### Keep working

- The header stats dot stays available for the retained session. If a transcript refresh fails, retained figures stay visible with an incompleteness warning and the reason.
- You can still paste into or type in a surviving shell. Agent automation (scheduled input, prompt queue delivery) stops once the agent loses ownership.
- If a write was only partly delivered before cancellation, Ilium refuses further input to that terminal. Copy the recovered text into another pane to continue.
- To continue the conversation under another provider, use **Convert to** from the tree menu; see [Session recovery](session-recovery.md#convert-a-session-between-claude-and-codex).

## The stats dot and session statistics

For a detected Claude Code or Codex pane, the second icon in the pane header opens a costs-and-stats popover. Hover previews it; click pins it. It is non-modal, so keystrokes keep reaching the agent. Click the icon or its close control to dismiss it.

The popover has four tabs: **Overview**, **Tokens**, **Activity** and **Prompts**. All data is parsed locally from the agent's own JSONL transcript on a low-priority worker thread; nothing is sent to the server or any network. Large transcripts are read incrementally. Dollar figures here appear only when the agent itself recorded them (Claude Code's own cost snapshot); the cost indicators described in [Agent cost](agent-cost.md) price tokens separately.

Previously read statistics remain visible while the same session refreshes. Ilium also keeps a bounded private local cache of statistics and read positions, so it can resume reading after a restart or when an in-memory entry is discarded. The cache can include recent prompts. If the cache is unavailable or its transcript checks fail, Ilium reads the transcript again; figures may take longer to appear.

## Agent usage

Open **Agent usage** from the tree's right-click menu. To add its icon to the tree footer, open Settings → Toolbar and choose **Add button**; the icon is not in the default layout. Escape or the close control returns to the workspace. The **Range** tabs at the top choose how far back to look: 6h, 12h, 1d, 3d, 7d (default), 14d or 1m. Click a tab or use ←/→; the choice is kept until the client restarts, and longer ranges fill in only as far as this client has observed ownership. Select an agent with ↑/↓ or the mouse. Clicking a row, or pressing Space, opens its breakdown and clicking or pressing Space again closes it; Enter opens the selected pane’s statistics when its session is known. Scroll with the wheel or Page Up/Down. Custom agents (profiles defined in Settings → Agents, such as Claude with its own environment variable) get their own section headed by the profile's icon and name instead of being counted under Claude or Codex, because they run on a different backend. They show no shared account total or quota, and a pane that switches between a custom agent and the built-in one keeps each period in its own section. Sessions with no open pane are listed too: Ilium scans the Claude (`~/.claude/projects`, or `CLAUDE_CONFIG_DIR`) and Codex (`~/.codex/sessions`, or `CODEX_HOME`) transcript stores for every session active in the selected range, counts only the usage inside that range (never the whole life of the session), and omits sessions with no usage in it. Codex sub-agent threads fold into their parent. A session that an Ilium pane owns, or owned, is shown only by its pane row so nothing is counted twice. Such a row is named from the Ilium session backups under the project's `.ilium/backups` and `.ilium/sessions` (the name the pane had), else the start of the session's first prompt, else the first eight characters of its id. The scan runs in the background, reads at most a bounded number of transcripts per pass and says so when it stops early.

Sessions found on disk whose transcript shows a Kilo Proxy launcher (the `kilo-search` tools recorded in the first records) run on another backend, so they get their own "Kilo Proxy · own backend · started outside Ilium" section instead of Claude. Accounting covers everything a session used, including advisor-tool calls (billed to the advisor model, e.g. Fable, from the reply's `usage.iterations`): for Claude the main transcript plus every sub-agent and dynamic-workflow transcript, for Codex the main rollout plus every sub-agent thread it spawned (including threads spawned by those threads). Bar width is estimated API list-price cost (tokens × price), so a longer bar is a costlier one. Segment colours follow model strength from cool to hot: light models (Haiku, Luna, mini) blue, standard (Sonnet, Terra) green, strong (Opus, Sol, GPT) amber, frontier (Fable, Astra) red; several models of one tier are lighter shades of that colour and unranked models are grey. Segments and the legend are ordered cool to hot.

The full-screen view groups current Claude and Codex agents, uses their tree titles, and shows model-coloured segments with a model legend. The view covers the selected range; it uses API-price weights as a comparison proxy, not subscription charges or a percentage of the weekly limit. Usage during ownership periods verified by this client is drawn with solid blocks (█). Events of the same linked session that predate the first observed ownership are drawn as a separately labelled historical estimate (▒) in the same model colour and are never presented as verified pane ownership. A session claimed by several panes at once is counted once in an explicit **Unassigned** line and attributed to none of them. Each row shows a short status (loaded, loading, unavailable, partial, unassigned); the full explanation, errors and token breakdown appear only in the selected row’s details. A model whose price is unsupported shows “weight unsupported” instead of a number, never 0.000. Prices come from the built-in table plus your `[cost.prices]` overrides. Transcript lines over 4 MiB are read in bounded form (head and tail only): Claude assistant records keep their usage, other oversized records such as tool output or images are skipped and counted, so they no longer make a session unavailable. Verified periods survive session changes, same-session renewals and closing the usage view, and their contributions use the pane’s current title. An unavailable agent retains its already verified closed periods, but its historical session does not establish ongoing ownership. A newly verified binding is required before attribution resumes. Overlapping ownership of the same session is excluded for every owner, including after a duplicate pane is removed. Ownership history lasts only for this client process and retains at most 512 periods and 2 MiB of metadata; capacity loss is shown explicitly and excludes earlier attribution conservatively. If a pane changes provider, its retained usage has a separate row in each provider section under the pane’s current title. Historical provider rows show only closed ownership and have no current account binding; Enter opens statistics only for the pane’s current provider. The first Codex counter interval crossing an ownership boundary is excluded, even if an older counter exists: its increase cannot be split reliably between earlier work and this pane. Later intervals use the new baseline. Unknown model weights, missing sessions, ambiguous duplicate bindings and incomplete time boundaries make the result partial. The same scale applies to all bars. The selected row breaks out fresh input, cache reads, cache writes and output; reasoning is already included in output.

A Claude account reading may appear from the local status-line quota observations. Its recorded time, reset and freshness are shown separately; a shared reading has unknown freshness. The reading is not linked to individual tree panes. A selected Codex pane may show the weekly account reading recorded in its own transcript, with its observation and reset times; the transcript does not establish account identity, so readings from different panes are not combined. A reading is discarded at its reset or when its timestamp predates its claimed weekly window. Outside-tree usage and the share of quota attributable to each agent remain unknown until account identity and a validated calibration are available. No provider request is made for this view.

Statistics can use a server-verified transcript in a custom Claude or Codex directory. The reader rechecks the transcript’s session and project before using it; a missing or mismatched path stays unavailable.

## Configuration reference

```toml
[detection]
working_poll_seconds = 10
idle_poll_seconds = 45
auto_answer_interstitial_prompts = true

[[detection.custom_signatures]]
process_name = "myagent"
agent_class  = "other"

[ui]
agent_monitoring_mode = "normal"          # or "attention" or "custom"
attention_running_indicator = "icon"
progress_max_lines = 4                    # 1 to 20
completed_progress_hide_after_seconds = 60  # 0 = never hide
last_prompt_enabled = true
last_prompt_max_lines = 4                 # 1 to 20
agent_toolbar_enabled = true
```

Invalid values are rejected with an explicit message rather than silently replaced (for example an unknown `agent_monitoring_mode`, or `progress_max_lines` outside 1 to 20). The config file lives at `~/.config/ilium/config.toml` on Linux.

## Troubleshooting

| Symptom | Likely cause and fix |
| --- | --- |
| A pane shows a plain terminal although an agent runs | The agent process name matches no signature. Add a custom signature, or check you launched the real CLI rather than a wrapper with a different process name |
| Status lags behind the screen | Lower `working_poll_seconds` or `idle_poll_seconds` (minimum 500 ms); shorter intervals cost more CPU |
| Footer vanished but I want it back | Set **Hide completed progress after** to Never |
| Terminal looks shorter than expected | Prompt, progress and toolbar displays reserve rows. Turn one off or lower its line limit |
| No "history file" menu item | Not Claude Code or Codex, transcript not yet verified, or discovery hit its limit |
| Attention mode shows no goal | An active goal is intentionally not an Attention signal; switch to Normal mode to see it |
