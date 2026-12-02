<p align="center"><img src="assets/ilium-mark.svg" alt="Ilium mark" width="68" height="68"></p>
<h1 align="center">Ilium</h1>
<p align="center"><strong>Running 100+ CLI agents across dozens of projects and need some help auto-organizing that mess?</strong><br>Keep agent work, terminals, editors, and boards together, with activity in view.</p>
<p align="center"><sub>Linux · macOS · Windows · Rust · MIT</sub></p>
<p align="center"><a href="#quick-start">Quick start</a> · <a href="#daily-use">Daily use</a> · <a href="#see-it-in-action">Demos</a> · <a href="#what-ilium-does">Features</a> · <a href="src/docs/README.md">Full documentation</a></p>

> This README is the short version. The [full documentation](src/docs/README.md) has the step-by-step guides, every setting, key and command.

## Quick start

Complete preview: [v0.1.1-preview.7](https://github.com/arthurwolf/ilium/releases/tag/v0.1.1-preview.7) is the complete bundle: Linux x86_64 (six formats), Linux ARM64 (six formats), macOS Apple Silicon (four formats), macOS Intel (four formats) and Windows x86_64 (three formats), 23 files in one immutable prerelease with one `SHA256SUMS`. The public downloads have been checked against that file. This prerelease is not marked as `latest`; the full cross-platform v0.1.1 release remains pending.

Files carried unchanged from earlier previews keep their original embedded versions. The six files new in this preview (macOS Intel tar.gz, ZIP, PKG and DMG, and Linux ARM64 rpm and Snap) were built natively on GitHub Actions runners and installed and run there.

**Limits of this preview:** the macOS packages (Apple Silicon and Intel) are unsigned and not notarized, so Gatekeeper warns: right-click and choose Open, or run `xattr -dr com.apple.quarantine <file>`. The Windows files are unsigned, so Microsoft Defender SmartScreen warns: choose More info, then Run anyway, after checking the SHA-256. Plugins are an unsupported development preview.

Plugin code is present for future integration and is not yet available for use.

Install on Linux or macOS (no root required):

```sh
curl --proto '=https' --tlsv1.2 -LsSf https://ilium-setup.pages.dev/install.sh | sh
```

The installer supports Linux x86_64 and ARM64 (aarch64) and macOS Apple Silicon and Intel; it checks each archive against a pinned SHA-256 before installing. Linux ARM64 has been verified natively in containers on an ARM64 runner and in an emulated guest.

Windows PowerShell (5.1 and 7):

```powershell
irm https://ilium-setup.pages.dev/install.ps1 | iex
```

Windows downloads (per-user setup `.exe`, `.msi` and ZIP; no administrator rights needed) are in the table below.

Direct downloads:

| System | Downloads / availability |
| --- | --- |
| Linux x86_64 (6 of 6 available and verified) | [tar.gz](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-linux-x86_64.tar.gz) · [deb](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-linux-x86_64.deb) · [rpm](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-linux-x86_64.rpm) · [AppImage](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-linux-x86_64.AppImage) · [Snap](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-linux-x86_64.snap) · [Flatpak](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-linux-x86_64.flatpak) |
| Linux ARM64 (6 of 6 available and verified; rpm and Snap installed and run natively on an ARM64 runner, the other four in an emulated guest) | [tar.gz](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-linux-aarch64.tar.gz) · [deb](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-linux-aarch64.deb) · [rpm](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-linux-aarch64.rpm) · [AppImage](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-linux-aarch64.AppImage) · [Snap](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-linux-aarch64.snap) · [Flatpak](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-linux-aarch64.flatpak) |
| macOS Apple Silicon (4 of 4 available and verified; native macOS build, tests and installed-package checks; unsigned, not notarized; animation add-ons disabled) | [tar.gz](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-macos-aarch64.tar.gz) · [ZIP](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-macos-aarch64.zip) · [PKG](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-macos-aarch64.pkg) · [DMG](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-macos-aarch64.dmg) |
| macOS Intel (4 of 4 available and verified; native macOS build, tests and installed-package checks; unsigned, not notarized; animation add-ons disabled) | [tar.gz](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-macos-x86_64.tar.gz) · [ZIP](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-macos-x86_64.zip) · [PKG](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-macos-x86_64.pkg) · [DMG](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-macos-x86_64.dmg) |
| Windows x86_64 (3 of 3 available and verified; native Windows build, tests and installer checks; unsigned, SmartScreen warns; animation add-ons disabled) | [setup EXE](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-windows-x86_64-setup.exe) · [MSI](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-windows-x86_64.msi) · [ZIP](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/ilium-windows-x86_64.zip) |

**Linux ARM64: 6 of 6 formats available and verified.** The rpm was installed and run in Fedora 41 and openSUSE Leap 15.6 aarch64 containers and the Snap on the host of a native ARM64 GitHub Actions runner; the tar.gz, deb, AppImage and Flatpak ran in an emulated ARM64 (QEMU) guest. All platforms are in the same prerelease, [v0.1.1-preview.7](https://github.com/arthurwolf/ilium/releases/tag/v0.1.1-preview.7).

Verify every package using [`SHA256SUMS`](https://github.com/arthurwolf/ilium/releases/download/v0.1.1-preview.7/SHA256SUMS) of `v0.1.1-preview.7`, which lists all 23 files. Details: [Installation](src/docs/installation.md).

The same 23 files plus `SHA256SUMS` are also published as one public OCI artifact, `ghcr.io/arthurwolf/ilium-release:v0.1.1-preview.7`. Retrieve it anonymously with [ORAS](https://oras.land/docs/installation/) (`oras pull ghcr.io/arthurwolf/ilium-release:v0.1.1-preview.7`), then check it with `sha256sum -c SHA256SUMS`.

Open a new terminal in your project and run `ilium`. First-run setup walks through AI providers, notification sounds, keyboard practice and an optional voice test. Reopen it with `ilium --onboarding` or **Settings → Guided setup**. For this preview, upgrade by installing a newer qualified package.

No Rust toolchain is needed for releases. Use a UTF-8 terminal with 256-colour support and install your agent CLI separately. Linux is the primary platform; macOS and Windows are implemented with different test coverage.

> **AI privacy:** First-run setup lets you choose Kilo Gateway, paid APIs, local Ollama or Skip. Automatic AI requests remain paused until setup finishes. Kilo Gateway sends prompts to its service. See [Inference and privacy](src/docs/inference-and-privacy.md).

More: [Getting started](src/docs/getting-started.md) · [Building from source](src/docs/building-from-source.md)

## See it in action

Open the [single-column demo gallery](src/docs/demos.md) for larger clips, recording notes, and feature guides.

<table width="100%">
<tbody>
<tr>
<td width="50%" valign="top">
<p><strong>Find the next agent that needs you</strong></p>
<p><a href="assets/demos/27-attention-queue.gif?raw=true"><img src="assets/demos/27-attention-queue.gif" alt="Open the attention queue, jump to an agent waiting for an answer, and find a completed turn with unread output." width="100%"></a></p>
</td>
<td width="50%" valign="top">
<p><strong>AI names agents and organizes the project tree</strong></p>
<p><a href="assets/demos/01-ai-tree.gif?raw=true"><img src="assets/demos/01-ai-tree.gif" alt="Watch Ilium group atlas work together, separate the coffee fund, and give agent panes descriptive titles." width="100%"></a></p>
</td>
</tr>
<tr>
<td width="50%" valign="top">
<p><strong>Control Ilium and prompt agents with voice</strong></p>
<p><a href="assets/demos/02-voice-control.gif?raw=true"><img src="assets/demos/02-voice-control.gif" alt="Six spoken commands open a terminal, open Settings and Triggers, close Settings and the terminal, then stop voice mode." width="100%"></a></p>
</td>
<td width="50%" valign="top">
<p><strong>Give agent panes automatic titles</strong></p>
<p><a href="assets/demos/03-contextual-titles.gif?raw=true"><img src="assets/demos/03-contextual-titles.gif" alt="Ilium titles one terminal DEPARTMENT LIST and an agent MOTH ADOPTION. The manually named Stamp desk stays as typed." width="100%"></a></p>
</td>
</tr>
<tr>
<td width="50%" valign="top">
<p><strong>Transfer a terminal screen between panes</strong></p>
<p><a href="assets/demos/05-screen-transfer.gif?raw=true"><img src="assets/demos/05-screen-transfer.gif" alt="Click the split arrow to paste the checker output into Codex for review before sending." width="100%"></a></p>
</td>
<td width="50%" valign="top">
<p><strong>Inspect agent usage and recorded costs</strong></p>
<p><a href="assets/demos/06-cost-and-stats.gif?raw=true"><img src="assets/demos/06-cost-and-stats.gif" alt="Open Costs and Stats for model usage, recorded spend, turn timing and provider rate limits." width="100%"></a></p>
</td>
</tr>
<tr>
<td width="50%" valign="top">
<p><strong>Track agent status and current goals</strong></p>
<p><a href="assets/demos/08-agent-activity.gif?raw=true"><img src="assets/demos/08-agent-activity.gif" alt="See an unread finished turn, an agent blocked on approval, and the finished agent’s output." width="100%"></a></p>
</td>
<td width="50%" valign="top">
<p><strong>Use agents, editors, and terminals side by side</strong></p>
<p><a href="assets/demos/10-mixed-splits.gif?raw=true"><img src="assets/demos/10-mixed-splits.gif" alt="Select a terminal, editor and two agent panes for one split, then return to the same layout after visiting another pane. Edited close-ups from the original capture." width="100%"></a></p>
</td>
</tr>
<tr>
<td width="50%" valign="top">
<p><strong>Select and copy terminal output</strong></p>
<p><a href="assets/demos/11-smart-copy.gif?raw=true"><img src="assets/demos/11-smart-copy.gif" alt="Select the recalled ingredient’s lot code with Smart Copy and paste only that code into Codex." width="100%"></a></p>
</td>
<td width="50%" valign="top">
<p><strong>Queue prompts for an agent</strong></p>
<p><a href="assets/demos/13-prompt-queue.gif?raw=true"><img src="assets/demos/13-prompt-queue.gif" alt="Queue two follow-ups for Claude. Ilium sends each one after the preceding turn finishes." width="100%"></a></p>
</td>
</tr>
<tr>
<td width="50%" valign="top">
<p><strong>Get results from background tasks</strong></p>
<p><a href="assets/demos/14-progress-monitor.gif?raw=true"><img src="assets/demos/14-progress-monitor.gif" alt="Inspect a running background job, watch the progress bar after Claude ends its turn, then see the completed result delivered to Claude. Edited close-ups from the original capture." width="100%"></a></p>
</td>
<td width="50%" valign="top">
<p><strong>Search agents, files, and terminals</strong></p>
<p><a href="assets/demos/17-workspace-search.gif?raw=true"><img src="assets/demos/17-workspace-search.gif" alt="Search for retry across terminal history, agents and files. Jump to the matching terminal output or open the editor at the matching line. Edited close-ups from the original capture." width="100%"></a></p>
</td>
</tr>
<tr>
<td width="50%" valign="top">
<p><strong>See live agent goals in the project tree</strong></p>
<p><a href="assets/demos/22-goal-indicators.gif?raw=true"><img src="assets/demos/22-goal-indicators.gif" alt="Pause and resume a real Codex goal. The goal icon changes in the tree, and its tooltip explains why." width="100%"></a></p>
</td>
<td width="50%" valign="top">
<p><strong>Recover a session after a simulated reboot</strong></p>
<p><a href="assets/demos/24-agents-survive-reboots.gif?raw=true"><img src="assets/demos/24-agents-survive-reboots.gif" alt="A local fixture saves a note and recovers it after an isolated Ilium server restart. The restart simulates a reboot." width="100%"></a></p>
</td>
</tr>
<tr>
<td width="50%" valign="top">
<p><strong>Choose an animation, then watch it play</strong></p>
<p><a href="assets/demos/26-animations.gif?raw=true"><img src="assets/demos/26-animations.gif" alt="Open Settings, choose Animations, and preview 13 moving backgrounds including moonlit water, 3D pipes and window sunlight. Contrast is raised for the gallery." width="100%"></a></p>
</td>
<td width="50%" valign="top">
<p><strong>Schedule input for a pane</strong></p>
<p><a href="assets/demos/04-scheduled-input.gif?raw=true"><img src="assets/demos/04-scheduled-input.gif" alt="Schedule ping for five seconds later. The local terminal fixture receives the line once." width="100%"></a></p>
</td>
</tr>
<tr>
<td width="50%" valign="top">
<p><strong>Set interface and board preferences</strong></p>
<p><a href="assets/demos/07a-settings-tour-a.gif?raw=true"><img src="assets/demos/07a-settings-tour-a.gif" alt="Choose tree width and padding, find keyboard bindings, and adjust an animated background." width="100%"></a></p>
</td>
<td width="50%" valign="top">
<p><strong>Configure voice and AI providers</strong></p>
<p><a href="assets/demos/07b-settings-tour-b.gif?raw=true"><img src="assets/demos/07b-settings-tour-b.gif" alt="Find voice input and output settings, reset planning, the inference provider picker and the voice instruction editor." width="100%"></a></p>
</td>
</tr>
<tr>
<td width="50%" valign="top">
<p><strong>Configure automatic titles</strong></p>
<p><a href="assets/demos/07c-settings-tour-c.gif?raw=true"><img src="assets/demos/07c-settings-tour-c.gif" alt="Configure automatic titles, event triggers, replies to terminal text, and agent setup instructions." width="100%"></a></p>
</td>
<td width="50%" valign="top">
<p><strong>Move panes without stopping their processes</strong></p>
<p><a href="assets/demos/09-pane-tree.gif?raw=true"><img src="assets/demos/09-pane-tree.gif" alt="Move the Tests terminal into the Exhibits group while its local heartbeat keeps running." width="100%"></a></p>
</td>
</tr>
<tr>
<td width="50%" valign="top">
<p><strong>Request updates from active agents</strong></p>
<p><a href="assets/demos/12-ask-for-update.gif?raw=true"><img src="assets/demos/12-ask-for-update.gif" alt="Ask a group for updates from its idle agents while an agent awaiting approval stays on its approval prompt." width="100%"></a></p>
</td>
<td width="50%" valign="top">
<p><strong>Track work on a Kanban board</strong></p>
<p><a href="assets/demos/15-kanban.gif?raw=true"><img src="assets/demos/15-kanban.gif" alt="Drag Add retry into Doing, check it off, add a note, then see the changes saved in Markdown." width="100%"></a></p>
</td>
</tr>
<tr>
<td width="50%" valign="top">
<p><strong>Start a Codex agent from a TODO</strong></p>
<p><a href="assets/demos/16-agent-from-line.gif?raw=true"><img src="assets/demos/16-agent-from-line.gif" alt="Right-click a TODO, pre-fill the task from that line, then see Codex add a missing semicolon. Edited close-ups from the original capture." width="100%"></a></p>
</td>
<td width="50%" valign="top">
<p><strong>Detach and reconnect while agents keep running</strong></p>
<p><a href="assets/demos/18-detach-reattach.gif?raw=true"><img src="assets/demos/18-detach-reattach.gif" alt="Detach to the shell, see the file count rise while Ilium is detached, then reattach and read the finished turn." width="100%"></a></p>
</td>
</tr>
<tr>
<td width="50%" valign="top">
<p><strong>Edit Markdown in a pane</strong></p>
<p><a href="assets/demos/19-markdown-editor.gif?raw=true"><img src="assets/demos/19-markdown-editor.gif" alt="Add a word in Markdown Source, see it in Rendered view, then find the same word in the saved file." width="100%"></a></p>
</td>
<td width="50%" valign="top">
<p><strong>Coordinate local models with Chatroom</strong></p>
<p><a href="assets/demos/20-chatroom.gif?raw=true"><img src="assets/demos/20-chatroom.gif" alt="A local planner posts a garden tip. A second local model reads it and replies. Chatroom shows both messages." width="100%"></a></p>
</td>
</tr>
<tr>
<td width="50%" valign="top">
<p><strong>Respond to confirmation prompts automatically</strong></p>
<p><a href="assets/demos/21-text-triggers.gif?raw=true"><img src="assets/demos/21-text-triggers.gif" alt="Set a trigger that matches an agent’s confirmation question and sends the configured reply." width="100%"></a></p>
</td>
<td width="50%" valign="top">
<p><strong>Restore a saved session</strong></p>
<p><a href="assets/demos/23-snapshot-resume.gif?raw=true"><img src="assets/demos/23-snapshot-resume.gif" alt="After an isolated server restart, the project tree and saved agent pane reappear. A local fixture resumes with its saved note." width="100%"></a></p>
</td>
</tr>
<tr>
<td width="50%" valign="top">
<p><strong>Create an isolated agent worktree</strong></p>
<p><a href="assets/demos/25-worktree-agent.gif?raw=true"><img src="assets/demos/25-worktree-agent.gif" alt="Open New agent in a worktree with Ctrl+B, then W. After creation, the tree shows agent/task beneath the agent and a local fixture runs in the separate checkout. Two close-ups from an isolated capture." width="100%"></a></p>
</td>
<td width="50%" valign="top">
<p><strong>Convert a session between Claude and Codex</strong></p>
<p><a href="assets/demos/26-convert-session.gif?raw=true"><img src="assets/demos/26-convert-session.gif" alt="Convert Claude to Codex and back. Both sessions recall the fictional lighthouse mascot from the imported conversation. Edited close-ups from the original capture." width="100%"></a></p>
</td>
</tr>
<tr>
<td width="50%" valign="top">
<p><strong>Queue access to a shared resource</strong></p>
<p><a href="assets/demos/28-resource-queue.gif?raw=true"><img src="assets/demos/28-resource-queue.gif" alt="Project A holds a shared slot, project B queues, B takes over after A releases, and B frees the slot." width="100%"></a></p>
</td>
<td width="50%" valign="top"></td>
</tr>
</tbody>
</table>

## Daily use

Prefix: `Ctrl+B`.

| After prefix | Action |
| --- | --- |
| `c` / `e` / `B` | New terminal / editor / board |
| `W` | New agent in a Git worktree |
| `g` / `"` | New group / split view |
| `m` / `,` | Move / rename the selected entry |
| `f` | Search agents, terminals, and files |
| `[` / `]` | Scroll pane history |
| `:` / `?` | Settings / key reference |
| `d` / `&` | Detach / kill the session |

Run `ilium` in the project directory to reattach. Press the prefix twice to send a literal prefix key to the focused pane. Remap it in Settings; `&` ends the session at once, without confirmation.

All keys, mouse use and remapping: [Getting started](src/docs/getting-started.md) and [Panes and layout](src/docs/panes-and-layout.md).

## What Ilium does

- **Arrange**: group panes and split the screen four ways. The project tree stays visible. [Panes and layout](src/docs/panes-and-layout.md)
- **Track**: identify agent CLIs from process trees and read activity from terminal screens, with optional model icons in the tree. Choose Normal or Attention status icons, or configure ordered Custom icon rules. Stale activity checks show a caution with their age on hover. [Agent monitoring](src/docs/agent-monitoring.md), [Custom status icons](src/docs/custom-status-icons.md)
- **Separate**: start agents in linked Git worktrees. Unclear file, process, or ownership state blocks cleanup. [Worktrees](src/docs/worktrees.md)
- **Resume**: detach without stopping panes. Recovery rebuilds the layout and relaunches pane programs. [Session recovery](src/docs/session-recovery.md)

Also included:

- An [attention queue](src/docs/attention-queue.md): one list of the agents that ask you a question, keep failing, wait on another agent, or changed, with a jump button and shortcut.
- Agent [cost tracking](src/docs/agent-cost.md) and [notifications](src/docs/notifications.md).
- Optional remote compaction of Claude and Codex sessions through your Inference model, configured in [Settings](src/docs/settings.md#remote-compaction).
- A compaction optimizer (**Settings → Optimization**) that scans your Codex and Claude Code transcripts and recommends the cheapest auto-compaction threshold, applied to the agent's own config only after you confirm, with one-click revert. See [Settings](src/docs/settings.md#optimization).
- AI [titles, tree organization and custom instructions](src/docs/titles-and-instructions.md), with [provider and privacy controls](src/docs/inference-and-privacy.md).
- [Voice control](src/docs/voice.md).
- [Scheduled input, text triggers, prompt queues, progress monitors and Chatroom](src/docs/automation.md).
- Optional, opt-in [polling detection](src/docs/polling-detection.md): flags agents that poll, repeat unchanged updates or churn waits, using bounded excerpts reviewed by OpenAI's Decisions API with your saved key, a spending ledger and a monthly cap. Findings are advisory; nothing is ever sent to an agent.
- [Shared resource queues](src/docs/resource-queues.md) for exclusive GPU and USB-board coordination across projects.
- [Editors, boards](src/docs/editors-and-boards.md) and [Smart Copy](src/docs/smart-copy.md).
- Ambient [animated backgrounds](src/docs/animations.md): landscapes, space, maps, live data, video and more, all sharing one look.

Agent worktrees and recovery in short: start an agent with `Ctrl+B W` or

```sh
ilium new-pane --worktree --branch agent/fix-login -- codex
```

Several agents can share an existing worktree. With two or more agents, the
worktree becomes an expandable leaf-icon row under the project, with its
agents fixed beneath it. A single agent keeps the compact branch line.

After a restart, Ilium restores the layout and relaunches pane programs, resuming verified Claude Code, Codex, or Antigravity sessions when provider data remains. Unsaved process state does not survive. Snapshots live in `<project>/.ilium/sessions/`; add `.ilium/` to `.gitignore` to keep them out of Git.

## Command line

| Command | What it does |
| --- | --- |
| `ilium` | Attach to or create the current project's `default` session. |
| `ilium new-session <name>` / `ilium ls` | Create or attach to a named session / list sessions. |
| `ilium new-pane [--keep-open] -- <cmd>` | Add a terminal pane without attaching the TUI. The pane closes when the command exits unless `--keep-open` is given. |
| `ilium chat --help` / `ilium progress --help` | Chatroom and progress commands. |
| `ilium voice say --help` | Typed voice input. |
| `ilium ctl <command>` | Full remote control for agents and scripts: read the tree as JSON/YAML/Markdown, create, move, rename, close and drive panes. Start with `ilium ctl guide`. |
| `ilium ctl agent-guide` | Learn the [agent monitoring loop](src/docs/monitoring-cli.md): block for changes, read a bounded digest, drill into one pane and acknowledge handled evidence. |
| `ilium panes` / `ilium broadcast <message>` | List panes, or message agents, across every running session; filter by project, agent, state, text or regex. |

Every command and flag: [Command-line reference](src/docs/cli-reference.md).

## Settings and data

Open Settings with `Ctrl+B :` and the key map with `Ctrl+B ?`. Global settings live in `~/.config/ilium/config.toml` on Linux. Terminals, agent detection and session storage work without an LLM; AI titles, tree organization and optional Smart Copy suggestions use the provider you choose. File logging is off by default. See [Settings](src/docs/settings.md) and [How it works](src/docs/how-it-works.md).

## Project, help, and licence

Report problems in [issues](https://github.com/arthurwolf/ilium/issues) with your version, OS, terminal, command and observed behaviour; remove private content from logs. Design: [ARCHITECTURE.md](ARCHITECTURE.md). Contribution rules: [CLAUDE.md](CLAUDE.md) and [Contributing](src/docs/contributing.md).

Ilium is [MIT licensed](LICENSE). The vendored `vt100` patch and `tui-tree-widget` fork retain their MIT licences. Cascadia Code uses SIL Open Font License 1.1; see the [font notice](ilium-client/assets/fonts/NOTICE.md).

Blocking failures appear as caution triangles beside affected agents and projects. Hover the triangle to read the cause; unavailable terminals also show their failure reason.
