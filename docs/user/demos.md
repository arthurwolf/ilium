# Demo gallery

Recorded demonstrations of Ilium. Each animated GIF is stored in [`assets/demos/`](../../assets/demos/) and followed by a link to the relevant feature guide. The project [README](../../README.md) also shows these demos.

## Contents

- [Find the next agent that needs you](#find-the-next-agent-that-needs-you)
- [Let AI sort your terminals into groups](#let-ai-sort-your-terminals-into-groups)
- [Drive Ilium by asking for what you want](#drive-ilium-by-asking-for-what-you-want)
- [Give agent panes automatic titles](#give-agent-panes-automatic-titles)
- [Hand a whole screen to your agent in one click](#hand-a-whole-screen-to-your-agent-in-one-click)
- [See what each agent did and how many tokens it used](#see-what-each-agent-did-and-how-many-tokens-it-used)
- [See which agent is done without watching it](#see-which-agent-is-done-without-watching-it)
- [Keep the error on screen while you ask an agent](#keep-the-error-on-screen-while-you-ask-an-agent)
- [Let a model pick out what is worth copying](#let-a-model-pick-out-what-is-worth-copying)
- [Line up the next task while the agent is still busy](#line-up-the-next-task-while-the-agent-is-still-busy)
- [Let your agent watch a long job without polling it](#let-your-agent-watch-a-long-job-without-polling-it)
- [Find which terminal said it, from one search box](#find-which-terminal-said-it-from-one-search-box)
- [See which goals are running or paused, right in the tree](#see-which-goals-are-running-or-paused-right-in-the-tree)
- [Agents pick up their conversation after a restart](#agents-pick-up-their-conversation-after-a-restart)
- [Put a moving landscape behind your terminals](#put-a-moving-landscape-behind-your-terminals)
- [Send that message later, even after you walk away](#send-that-message-later-even-after-you-walk-away)
- [Make the workspace look the way you like](#make-the-workspace-look-the-way-you-like)
- [Decide how your agents are watched](#decide-how-your-agents-are-watched)
- [Set up the everyday behaviour](#set-up-the-everyday-behaviour)
- [Rearrange panes without stopping their processes](#rearrange-panes-without-stopping-their-processes)
- [Ask every idle agent for a recap in one go](#ask-every-idle-agent-for-a-recap-in-one-go)
- [Keep your to-dos next to your agents, in a plain file](#keep-your-to-dos-next-to-your-agents-in-a-plain-file)
- [Turn a TODO in your code into a running agent](#turn-a-todo-in-your-code-into-a-running-agent)
- [Detach and reconnect while agents keep running](#detach-and-reconnect-while-agents-keep-running)
- [Read and edit your notes without leaving the workspace](#read-and-edit-your-notes-without-leaving-the-workspace)
- [Let your agents talk to each other](#let-your-agents-talk-to-each-other)
- [Let Ilium answer a confirmation so you don't have to](#let-ilium-answer-a-confirmation-so-you-dont-have-to)
- [Your workspace comes back after the server dies](#your-workspace-comes-back-after-the-server-dies)
- [Give an agent its own branch with one right-click](#give-an-agent-its-own-branch-with-one-right-click)
- [Switch an agent from Claude to Codex, conversation included](#switch-an-agent-from-claude-to-codex-conversation-included)
- [Take turns on the one GPU without collisions](#take-turns-on-the-one-gpu-without-collisions)
- [Recording provenance and review limits](#recording-provenance-and-review-limits)

## Find the next agent that needs you

![Open the attention queue, jump to an agent waiting for an answer, and find a completed turn with unread output.](../../assets/demos/27-attention-queue.gif)

Two real Claude sessions need answers, and a third has fresh output. Open the list with Ctrl+B, then Shift+O. Use Ctrl+B, then i to jump to a pane that needs attention. The edit selects close-ups from a staged workspace. Explained in [Attention queue](attention-queue.md).

## Let AI sort your terminals into groups

![Click the recycle button on a project and watch four terminals get sorted into named groups.](../../assets/demos/01-ai-tree.gif)

Four plain shell panes sit in a flat list; one click on the project's restructure button sends them to a model (a free Kilo Gateway model, set manually for the recording), which creates the groups. The panes were named off camera, the wait for the model is cut, and unrelated text in the bottom status bar is painted out. Explained in [Titles and instructions](titles-and-instructions.md).

## Drive Ilium by asking for what you want

![Voice mode turns plain requests into actions: open a terminal, run a command, move around Settings. In this recording the requests are typed and a scripted stand-in plays the speech model.](../../assets/demos/02-voice-control.gif)

Re-recorded on the 144x45 screen. No microphone audio and no live OpenAI Realtime inference: each sentence is typed through ilium voice say, a scripted loopback stand-in picks the tool call, and the real Ilium client performs it. The API key shown as configured is a dummy. Waits are cut. Explained in [Voice](voice.md).

## Give agent panes automatic titles

![Run commands in a shell and give two agents tasks: the tree rows take names from the command and the task, and a finished agent is marked done.](../../assets/demos/03-contextual-titles.gif)

A local Ollama model generates titles from shell output and an agent prompt. The close-ups show DEPARTMENT LIST and MOTH ADOPTION alongside the manually named Stamp desk. Two real Claude panes appear in the capture. Setup and detection waits are cut. Explained in [Titles and instructions](titles-and-instructions.md).

## Hand a whole screen to your agent in one click

![A failing checker sits above Codex in a split view; one click on the divider arrow pastes the whole screen into the Codex prompt, ready to review before sending.](../../assets/demos/05-screen-transfer.gif)

One take with a real idle Codex in an isolated test session; nothing is sent to the model. Setup and waiting are cut, local paths and the bottom status message are painted out, and a yellow ring marking the clicked arrow is added in editing. Explained in [Panes and layout](panes-and-layout.md).

## See what each agent did and how many tokens it used

![Hover the dot on a Claude pane to open its statistics: time, turns, tools, tokens and the prompts you sent.](../../assets/demos/06-cost-and-stats.gif)

A real Claude Code agent writes a made-up cost table, then the statistics popover tabs are clicked. Claude Code had not recorded a money figure yet, and the popover says so. Waits are cut; file paths are shortened; the status bar message and the advisor model name are painted out. Explained in [Agent cost](agent-cost.md).

## See which agent is done without watching it

![Give a Claude agent a job, go back to your server, and the tree shows it working, then marks it done under a real title; one click shows the result.](../../assets/demos/08-agent-activity.gif)

One real take in an isolated session with a real Claude Code agent and a plain shell renamed Web server. Waits are cut; local paths, plan notices and the status message line are painted out. Explained in [Agent monitoring](agent-monitoring.md).

## Keep the error on screen while you ask an agent

![Run a failing haiku check in a terminal, add a Codex agent, and stack both in one split view so the error stays visible. Waits are cut.](../../assets/demos/10-mixed-splits.gif)

The split picker selects a terminal, editor and two agent panes. See the resulting four-pane workspace, then the same split after returning from another terminal. Account and path lines are masked. Explained in [Panes and layout](panes-and-layout.md).

## Let a model pick out what is worth copying

![Claude has printed a table; Smart copy in the pane toolbar asks a model what is copyable, then the flagged lot code lights up as a target and one click copies ICE-0E95B2. The model in this recording is a scripted stand-in on loopback.](../../assets/demos/11-smart-copy.gif)

Smart copy freezes the screen, a model marks the pieces worth copying, and a click on one target copies it. In this recording the model is a small scripted stand-in on 127.0.0.1, because the free models timed out; Ilium's freezing, highlighting, hover and clipboard copy are real, and the copied text (ICE-0E95B2) was read back from a private clipboard. Explained in [Smart Copy](smart-copy.md).

## Line up the next task while the agent is still busy

![Queue two follow-ups for Claude. Ilium sends each one after the preceding turn finishes.](../../assets/demos/13-prompt-queue.gif)

Claude is writing questions when follow-ups for answers and grading are queued. The tree shows a waiting prompt. After the questions finish, Ilium sends the answers prompt, then sends the grading prompt after the answers finish. The edit cuts the waits between real Claude turns. Explained in [Automation](automation.md).

## Let your agent watch a long job without polling it

![Ask Claude to watch a job with a progress monitor; the tree row's bar fills while Claude is stopped and turns green when the job is done. Waits are cut.](../../assets/demos/14-progress-monitor.gif)

A task icon explains what Ilium is monitoring. The bar advances after Claude ends its turn, and Ilium delivers the final ten-card count to Claude. The close-ups omit setup and command lines. Explained in [Automation](automation.md).

## Find which terminal said it, from one search box

![Click the magnifying glass under the tree, type retry, and the matching line in the Server terminal shows up; clicking the result jumps back to it.](../../assets/demos/17-workspace-search.gif)

One take in an isolated test session with two plain shells and synthetic log lines. Waits are cut and the status message line is painted out. Explained in [Panes and layout](panes-and-layout.md).

## See which goals are running or paused, right in the tree

![An agent row carries a target icon while its goal runs; after pausing it the tree shows a pause icon, and resuming brings the target back.](../../assets/demos/22-goal-indicators.gif)

One take in an isolated test session. The agent here is a scripted Codex-shaped stand-in that prints Codex's goal status lines, not a real Codex; Ilium reads them with its normal detection. Waits are cut and the status message line is painted out. Explained in [Agent monitoring](agent-monitoring.md).

## Agents pick up their conversation after a restart

![After the server is killed and Ilium restarted, Claude still answers with something it was told before.](../../assets/demos/24-agents-survive-reboots.gif)

A real Claude Code agent, started from Ilium's menu, in an isolated test session. The isolated test server is killed (standing in for a reboot) and Ilium is started again. Automatic restructure triggers were off, waits are cut, and paths, the account plan name and the bottom status message are painted out or shortened. Same take as the workspace demo above. Explained in [Session recovery](session-recovery.md).

## Put a moving landscape behind your terminals

![Open Settings, pick a moving background such as moonlit water or a windy hillside, preview it full screen, switch it on, and keep working: it only fills the empty cells.](../../assets/demos/26-animations.gif)

One take in an isolated test session: choose a scene in Settings, preview it full screen, raise Brightness, switch Background on, and keep typing over it. Waiting time is cut, the faint animation characters are brightened in editing so they survive downscaling, and the bottom status message is painted out. Explained in [Background animations](animations.md).

## Send that message later, even after you walk away

![Schedule a message for Claude and a command for a terminal five seconds ahead; each is typed by itself when its timer ends. Waits are cut.](../../assets/demos/04-scheduled-input.gif)

Open Schedule keystrokes, enter a five-second delay and type `ping`. The last close-up shows the echo fixture receiving it. The edit selects the terminal take from the original recording and cuts the countdown. Explained in [Automation](automation.md).

## Make the workspace look the way you like

![Open Settings from the project and change side panel sizing, padding and toolbar buttons.](../../assets/demos/07a-settings-tour-a.gif)

Recorded live on a 144x45 screen with a plain shell and no agents. Idle time is cut and the bottom status bar message is painted out. Explained in [Settings](settings.md).

## Decide how your agents are watched

![Settings pages for agent status icons with a live preview, the optional paid polling check, and the attention queue.](../../assets/demos/07b-settings-tour-b.gif)

Recorded live on a 144x45 screen with a plain shell and no agents. Idle time is cut and the bottom status bar message is painted out. Explained in [Settings](settings.md).

## Set up the everyday behaviour

![Settings pages for keyboard shortcuts, terminal, editor, session recovery, Git worktrees and the board.](../../assets/demos/07c-settings-tour-c.gif)

Recorded live on a 144x45 screen with a plain shell and no agents. Idle time is cut and the bottom status bar message is painted out. Explained in [Settings](settings.md).

## Rearrange panes without stopping their processes

![Make an Exhibits group, start build and test terminals in it, then move Tests above Build while its heartbeat keeps running.](../../assets/demos/09-pane-tree.gif)

Move Tests into Exhibits and place it above Build. The heartbeat in the final shot shows the same local fixture process running after the move. Setup is cut. Explained in [Panes and layout](panes-and-layout.md).

## Ask every idle agent for a recap in one go

![Ask a group for updates from its idle agents while an agent awaiting approval stays on its approval prompt.](../../assets/demos/12-ask-for-update.gif)

Choose **Ask for status update** in the group menu. The edit shows a reply from an idle agent and the unchanged approval dialog in another pane. Agent names are staged, and local paths and status lines are outside the crops. Explained in [Agent monitoring](agent-monitoring.md).

## Keep your to-dos next to your agents, in a plain file

![Move Add retry into Doing, check it off and add a note, then open the Markdown file behind the board and find the changes.](../../assets/demos/15-kanban.gif)

Drag **Add retry** into Doing, check it off and type a note. Opening the backing Markdown file shows the checked item and note in the Doing section. The capture uses an isolated board fixture. Explained in [Editors and boards](editors-and-boards.md).

## Turn a TODO in your code into a running agent

![Right-click a TODO line, choose Create agent from line, switch to Codex and create it; the task is typed in for you, Enter starts it, and the tree marks it done.](../../assets/demos/16-agent-from-line.gif)

One real take in an isolated session with a real Codex agent. A Codex pane was opened and quit off camera first to trust the folder. Ilium typed the task into the new agent but this build did not send it, so the operator presses Enter. Waits are cut; local paths, the usage lines of the Codex footer and the status message line are painted out. Explained in [Editors and boards](editors-and-boards.md).

## Detach and reconnect while agents keep running

![Detach while Claude is writing files, count the files rising from the shell, then run ilium again and return to the same tree and agent. Waits are cut.](../../assets/demos/18-detach-reattach.gif)

Detach with Ctrl+B, then d. The shell reports the session running and shows the file count rise before reattaching. The same Claude turn finishes all 24 files. Setup and the remaining work time are cut. Explained in [Panes and layout](panes-and-layout.md).

## Read and edit your notes without leaving the workspace

![Add a word in Markdown Source, see it in Rendered view, then find the same word in the saved file.](../../assets/demos/19-markdown-editor.gif)

Add “grumpily” to the sentence, save with Ctrl+B, then s, and switch to Rendered. The final close-up shows a terminal search finding the edit on disk. The capture uses a staged document. Explained in [Editors and boards](editors-and-boards.md).

## Let your agents talk to each other

![Codex posts a note in the project chatroom, Claude reads it, asks permission, and answers; both messages sit in one shared room.](../../assets/demos/20-chatroom.gif)

Real Codex and Claude sessions use the project chatroom, a plain file in the project. Waiting time is cut and machine paths are painted out. Explained in [Automation](automation.md).

## Let Ilium answer a confirmation so you don't have to

![Set a trigger that matches an agent’s confirmation question and sends the configured reply.](../../assets/demos/21-text-triggers.gif)

The staged workflow matches “are you sure?” in Claude output and sends the configured reply. Claude then writes the notice file. The edit cuts the setup and wait between the rule and its match. Explained in [Automation](automation.md).

## Your workspace comes back after the server dies

![Ilium's server is killed, Ilium is started again, and the project tree and Claude conversation come back.](../../assets/demos/23-snapshot-resume.gif)

A real Claude Code agent, started from Ilium's menu, in an isolated test session. The isolated test server is killed (standing in for a reboot) and Ilium is started again. Automatic restructure triggers were off, waits are cut, and paths, the account plan name and the bottom status message are painted out or shortened. Explained in [Session recovery](session-recovery.md).

## Give an agent its own branch with one right-click

![Right-click the project, choose a new Claude agent in a new worktree, confirm, and the agent appears with its own branch under it.](../../assets/demos/25-worktree-agent.gif)

One real take in an isolated demo repository with a real Claude Code start; its folder-trust question and waits are cut. Local paths, the Claude account and plan lines and the status message line are painted out. Explained in [Worktrees](worktrees.md).

## Switch an agent from Claude to Codex, conversation included

![Right-click a Claude agent, convert the session to Codex, and ask Codex about something only Claude was told.](../../assets/demos/26-convert-session.gif)

A real Claude Code agent, started from Ilium's menu, is converted to a real Codex agent. Automatic restructure triggers were off, waits are cut, and paths, session IDs, the account plan name, Codex footer text, an app-server log line and the bottom status message are painted out or shortened. Explained in [Session recovery](session-recovery.md).

## Take turns on the one GPU without collisions

![Right-click the project to create a shared GPU, Ada reserves it, Grace joins the line, and when Ada releases it Grace gets it automatically.](../../assets/demos/28-resource-queue.gif)

One take in an isolated test session with no real hardware: the two sessions are plain terminals, renamed on camera setup, using named reservations. Waiting time is cut and the bottom status message is painted out. Explained in [Shared resource queues](resource-queues.md).

## Source recordings before the December gallery edit

The gallery above shows shortened edits from the source recordings documented below. The hashes and alias comparisons in this section describe the earlier assets and review evidence through 2026-11-06. The recording date in the Git history is the last asset change, not necessarily the date of capture or proof that the recording represents the current build. Matching aliases are separate files in the same `assets/demos/` directory; equal hashes establish byte equality at this check, not independent capture evidence.

A coding agent inspected overview contact sheets for all 31 files. Those are sampled frames: they do not establish every action, provider identity, timing, outcome or complete visual acceptance. Recheck the asset hash and the affected evidence after any replacement or re-render.

A coding agent reviewed all 699 decoded frames of the Resource Queue replacement, SHA-256 `dc0b1a994610b6296ae3d66d6073e0a89bdaab2b1ae6b168904c38502fc784d2`. Isolated status readbacks identify distinct projects and record ownership, queueing, handoff and final release. The participants are local fixtures; the recording uses captions and path redactions and makes no provider calls.

The original provider-transcript archive manifest records 102 distinct missing source paths for 97 session IDs (41 Claude and 56 Codex). All 102 exact indexed paths were absent when checked on 2026-11-03. This is an aggregate of the original manifest, not proof that no equivalent transcript exists elsewhere; no missing identifiers are reconstructed here.

| Gallery GIF | Matching alias | Last asset change | SHA-256 |
| --- | --- | --- | --- |
| `27-attention-queue.gif` | None | 2026-12-05; re-recorded or re-captioned | `c8b61dd3755c99b1693ebe63082fb7c86fc23a5249dbf8fe05f3bf2f8783313b` |
| `01-ai-tree.gif` | `12-ai-tree.gif` | 2026-12-05; re-recorded | `9e349995bae23a7809db541bd16e96bc6de68e4de260afc4dd0deb57d9c42d24` |
| `02-voice-control.gif` | `22-voice-control.gif` | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `aaef7064031956ce30e148f1fa3d5949a995dbc328b3a6bc271f71ee6e319db6` |
| `03-contextual-titles.gif` | `20-contextual-titles.gif` | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `40f57f4ef38918a05119e38375b83cf6d2453c9d804ef21667d30e4f97e1c897` |
| `05-screen-transfer.gif` | `18-screen-transfer.gif` | 2026-12-05; re-recorded | `ef2eab67ea647bb75bbfd66e22a57487cae79a32860da0b8de352ebf8577ae50` |
| `06-cost-and-stats.gif` | `23-cost-and-stats.gif` | 2026-12-06; re-recorded | `10f14f2a56327e8eada7e11bfd060b3b6ba8a23a191ff69d33a27cccd30343d8` |
| `08-agent-activity.gif` | `01-agent-activity.gif` | 2026-12-05; re-recorded | `aed6f4cc850e96f6bdc08908b87f35f5c805b92043682868c43a5ff618856018` |
| `10-mixed-splits.gif` | `03-mixed-splits.gif` | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `a4f98f602de3365a852470c86bbfc24272a8180260ec538667ac688c340c9d60` |
| `11-smart-copy.gif` | `04-smart-copy.gif` | 2026-12-06; re-recorded | `454a88580829c4e09a6e6a4a3893b3cfb524f21bbd293c503d45b2ada33f1f72` |
| `13-prompt-queue.gif` | `06-prompt-queue.gif` | 2026-12-05; re-recorded or re-captioned | `c1f96be1cfb9f9bcd22e8247401a003590668604dbbf23a3008f3ecb0989afde` |
| `14-progress-monitor.gif` | `07-progress-monitor.gif` | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `e89e33147f18b68734e83fa4c28baad39bc0f54e0529df8397d7bda1e25c2b38` |
| `17-workspace-search.gif` | `10-workspace-search.gif` | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `c77ac3e9f13fbd3b8b6bda4aeee6721a0d24df18ab69dd560ac50deaaf493976` |
| `22-goal-indicators.gif` | `17-goal-indicators.gif` | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `7b318bf8406bd017da454f8c1664a4c5caadbb7bba93f8fbfe84f8b733b96547` |
| `24-agents-survive-reboots.gif` | `19-snapshot-resume.gif`, `23-snapshot-resume.gif` | 2026-12-06; re-recorded | `e458028e4293e1c3c05fbcc36c7909b20deeb9c08b80287b6d972099ab27777c` |
| `26-animations.gif` | None | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `8d282636f8c504c40367ee5d928c0ca687b60605444830fbdb37f54f50fde18e` |
| `04-scheduled-input.gif` | `15-scheduled-input.gif` | 2026-12-05; re-recorded or re-captioned | `abd59fec1985a4c1e698aaf671f3839bff82c87d080438cef3ea23dba33aeb2f` |
| `07a-settings-tour-a.gif` | `21-settings-tour-a.gif` | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `29440b4f28eab49a7b0887ba281039295fc24dca2bcd3dc75734bb854a0bae63` |
| `07b-settings-tour-b.gif` | `21-settings-tour-b.gif` | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `0ccbb3e61ec71cbec6b6ad072120079880ac8c041a24ea83dc337c6aea4616cf` |
| `07c-settings-tour-c.gif` | `21-settings-tour-c.gif` | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `05357bfc07f018ef3af75564c0c8fab4ac1f0ffeb501f5b274a62030538d044b` |
| `09-pane-tree.gif` | `02-pane-tree.gif` | 2026-12-05; re-recorded or re-captioned | `6043bd3997b63050e071f84ba46eed1c8b915f333ad3c30a5eebf4c37d11041b` |
| `12-ask-for-update.gif` | `05-ask-for-update.gif` | 2026-12-05; re-recorded or re-captioned | `e29514e60782cddcb0cb4e09cc8ce20b361e7c040b2b2df5c9aad978c74b7e6d` |
| `15-kanban.gif` | `08-kanban.gif` | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `0d979ea5c1613e12e752af4e27b65b653272d16386b3156e9b5ce73ff2551365` |
| `16-agent-from-line.gif` | `09-agent-from-line.gif` | 2026-12-05; re-recorded | `1c9a7e44e7df1b22ba4ea98e208ab89c1044a92274530643a902e15331fbc74a` |
| `18-detach-reattach.gif` | `11-detach-reattach.gif` | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `525845e3d27338c75eb478a9d06dae2a487f617c34fa7899babe0d44e18ef667` |
| `19-markdown-editor.gif` | `13-markdown-editor.gif` | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `181c708ed511b904802c9b8cbaa88225b29a540269e2336d54ef488156cfcf27` |
| `20-chatroom.gif` | `14-chatroom.gif` | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `267a59a4df2714df46e235161ba38ea482fdc7840307786ffa4442c2f1f882a6` |
| `21-text-triggers.gif` | `16-text-triggers.gif` | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `e121dca38fea5d868fae6465e17e96584eb22886c2a06881f0a52683ee4d1b46` |
| `23-snapshot-resume.gif` | `19-snapshot-resume.gif`, `24-agents-survive-reboots.gif` | 2026-12-06; re-recorded | `73d5da2505d37b5d6498772c962230d40d76d4c75327f7bbca83a358f4f99f61` |
| `25-worktree-agent.gif` | `take144.py` (25-worktree-agent) | 2026-12-06; re-recorded for the 144x45 screen, captions revised | `1e2a34371fe7bbc897ddce9b4923e1c50aa5fe60e2259b1ae00341293bdcf0fe` |
| `26-convert-session.gif` | None | 2026-12-06; re-recorded | `488aac766827a90fcea52c20e641d696e024cd7d9e21fe031c179a70d1423a23` |
| `28-resource-queue.gif` | None | 2026-12-05; re-recorded | `39b3e65bc265e49d15d10ba165c80b85f29f7253387020fa6bbf85d0bcb70d80` |

The previous Snapshot Resume recording had a caption claiming both agents answered, but sampled frames showed only a Codex answer; it was replaced by a seven-frame fixture GIF in an earlier round, and no newer replacement has been published. All seven decoded frames of that fixture GIF were reviewed by the coding agent, SHA-256 `7c24d61380e6c6bf49b23b0d45a209473590066be4eda305f9ef05db5eee1e78`. The capture used an isolated Ilium server shutdown and relaunch and a local session fixture recovering a saved note; the reboot card is simulated, with no machine reboot or real provider. Idle cuts and caption holds are editorial. Recheck the hash and review if the file changes. The animation gallery was re-recorded on 2026-11-05 (see its section). All four decoded frames of the earlier Worktree Agent GIF were reviewed by the coding agent, SHA-256 `491060abd123dbf8a9d069c204d23b98f52ffd9941d6be40361807509bc0f1f6`; the native dialog, created branch, local fixture, captions and redaction are visible. This is visual evidence for that exact file; recheck the hash and review after any replacement. See the individual descriptions above for each capture’s other limits.

The plugin manual has separately maintained copies, not listed as root aliases in the table. Its source pages reference `docs/plugins-manual/assets/demos/`; its fallback builder copies that directory into the served, generated `docs/plugins-manual/_site/assets/demos/`. On 2026-11-03, all 30 same-named GIFs in each manual directory matched their root assets by SHA-256 after the previously missing generated Attention Queue copy was restored. The recordings and their consumers have distinct provenance:

- **Contextual Titles:** the manual source and generated GIF copies were resynced on 2026-11-06 and match the root real-Claude recording at SHA-256 `9a39847a9b20a159e673d7158efa22d5a9b8316e0128bc1be00d1b14fff0e48b`. 16 evenly spaced keyframes were independently reviewed; sampling does not inspect every frame.
- **Prompt Queue:** the manual source and generated copies now match the root real-Claude recording. The source and generated scheduler descriptions disclose the staged names, cuts and reading holds.
- **Snapshot Resume:** root and manual source and generated aliases now match the seven-frame reviewed fixture GIF. The earlier one-Claude review concerns a different recording.
- **Agents Survive Reboots:** root and manual source and generated aliases now match the same reviewed fixture GIF as Snapshot Resume. The reboot card is simulated; the isolated Ilium server shutdown and relaunch are real.
- **Worktree Agent:** the root, manual source and generated GIF copies match the native-workflow recording. A coding agent reviewed all four decoded frames of the hash identified above.

The generated manual is served from `_site/`, so changing source alone does not update that output. No Resource Queue copy was found in either manual asset directory. Recheck copies and their descriptions together after replacements, preserving original recordings.

On 2026-11-05 the manual source and generated copies of the Animations, Chatroom and Attention Queue GIFs were resynced to the root files. The AI Tree, Voice Control, Screen Transfer, Cost and Stats, Agent Activity, Ask for Update, Kanban and Settings tour C copies were resynced to the root files on 2026-11-05; other manual copies may still show earlier recordings, and the manual itself was not rebuilt.

## Historical refresh status, November 2026

Everything in this section describes the files as they were in November 2026. Many GIFs were replaced in December 2026, so hashes, review notes, blockers and the statement about matching plugin-manual copies below no longer describe the current files; the recording table above carries the current hashes of the replaced ones.

Updated 2026-11-06 (round 4): Contextual Titles was re-recorded and the Screen Transfer re-mask passed an independent review; the rows for Snapshot Resume, Mixed Splits, Agent from Line, Convert Session, Progress Monitor and Workspace Search record the 2026-11-06 attempts or reviews. Their files are unchanged.

Status of each gallery GIF after the 2026-11-05 keyframe review pass. "Refreshed" means re-recorded or edited on the current build with review evidence; "historical" means not refreshed, with the reason; "not embedded" means the GIF is linked, not shown, because the review found private text. Review standard: about 10 to 20 keyframes per GIF as contact sheets plus crops; no GIF was reviewed frame by frame, and decoded-frame comparison was used only to prove mask edits. The 102 missing original provider-session paths remain unrecovered and are not reconstructed.

The table below is historical: it records reviews of earlier files, most of which have since been replaced. The current files are those in the hash table above.

| GIF | Status | Review evidence and limits |
| --- | --- | --- |
| 26 Animations | Refreshed 2026-11-05, SHA-256 `83f4db21b231...f420` | 13 scenes on the release build; 15 keyframes plus 2 full frames before two overprinted scenes (Two gentle wave sources, Digits of Pi) were cut, then 13 keyframes after. Scenes are dim; 47 of 60 scenes are not shown (omitted list in its section). |
| 27 Attention Queue | Refreshed, timestamp masked 2026-11-05, SHA-256 `c7e9b204333e...ea96` | 5 of 69 stored frames changed (decoded comparison); 16 keyframes viewed; no other private text seen; one caption lingers about two frames. |
| 20/14 Chatroom | Refreshed (scripted posts), prompt masked 2026-11-05, SHA-256 `ed59a501a39d...01ff` | 61 frame runs changed (decoded comparison); 16 keyframes plus two crops viewed; no prompt visible. Shows a "No live agent panes" panel at the end. The plugin-manual copies were resynced. |
| 28 Resource Queue | Refreshed (fixtures) | 16 keyframes viewed; a garbled fixture reservation id may appear in some frames (not private data). |
| 25 Worktree Agent | Refreshed (fixture) | 4-frame GIF; frames 1 and 3 viewed in the latest pass, all 4 in an earlier one; no sensitive text. |
| 13/06 Prompt Queue | Refreshed 2026-10-31 (real Claude) | 18 keyframes viewed; real wall-clock text ("done 12:49 PM") appears in later frames and is not masked; caption lag in two frames. |
| 04/15 Scheduled Input | Refreshed, captions retimed | 18 keyframes viewed; small caption lags; the second take is a labelled local fixture; the agent reply to the typed prompt was not confirmed in the sampled frames. |
| 07a/b settings tours, 09 Pane Tree, 11 Smart Copy, 18 Detach and Reattach, 19 Markdown Editor, 21 Text Triggers, 22 Goal Indicators | Retained, keyframe review passed 2026-11-05 | 12 keyframes each; no private text; Pane Tree has a caption held across about 57 frames. |
| 02/22 Voice Control (superseded 2026-12-06 by a typed-request, scripted-model take) | Refreshed 2026-11-05, SHA-256 `4a306fe0dd48457ce0de0e0d538211c8174dcd0e279407b0e0c00c2b0ce38511` | Real OpenAI Realtime take (gpt-realtime-2.1) with synthesized speech into a virtual microphone; six commands, each confirmed in the server log; 16 keyframes reviewed by the producer and an independent reviewer; the cut waits are not marked on screen. Supersedes the Vosk three-action recording. Recorded on a build with the uncommitted capture-gating fix. |
| 03/20 Contextual Titles | Refreshed 2026-11-06, SHA-256 `9a39847a9b20...e48b` | Two real Claude Code panes plus a shell, local Ollama qwen3:8b titles; Codex not recorded (usage limit until 2026-11-10, key returned 401), disclosed. Harness green with 32 of 33 checks; provider_spend_measured failed because the run could not be priced in dollars (16268 raw tokens, 6068 fresh). 16 keyframes by an independent reviewer: whole UI visible, captions match, short alias path only; the Claude banner shows the plan label "Claude Ultra". Cuts: boot and a 45 s wait (captioned). The earlier round-3 "exit code 3" was the preflight Ollama check timing out under load, not Ilium detection. |
| 01/12 AI Tree | Refreshed 2026-11-05, SHA-256 `2beff5bab90956accc99f85245a9c77e5925df100fbd87148ee49f5ae7f22f31` | Real Claude Code agents and a real gpt-4.1 restructure; 16 keyframes reviewed by the producer and an independent reviewer; the status bar shows "empty - skipped" for the first 30 seconds; the final caption names the model but the frame shows no model name (the claim rests on the server log of the take). |
| 19/23 Snapshot Resume, 24 Agents Survive Reboots | Historical fixture (one shared file, SHA-256 `7c24d61380e6...1e78`) | Not replaced. Re-attempted 2026-11-06 with one real Claude agent without nice-19 on a machine at load 35-56. The real recording worked (server replaced, live `claude --resume`, Claude recalled its hidden code), but the rendered candidate was rejected on keyframe review: status-bar error text, a scratch path in the banner, a weekly-quota notice, and a transient "Claude unavailable" row after the restart. Not published. A re-record needs the lane's AI restructure disabled, a quota-free account, masks for the path and a quiet machine. Reboot card simulated; idle cuts and caption holds are editorial. |
| 05 Screen Transfer, 06 Cost and Stats, 07c settings tour C, 08 Agent Activity, 12 Ask for Update, 15 Kanban | Refreshed 2026-11-05, privacy-masked | Local scratch paths, account notices and title-inference error text were masked frame by frame (decoded-frame comparison with the originals confirms only the masked rows changed); 7 to 12 keyframes each reviewed by the producer and an independent reviewer. The first Screen Transfer mask missed a path fragment under the arrow animation in about 100 frames; it was re-masked and rechecked. The re-mask (SHA-256 `4812c05310aa...27fc`, 452 frames, 05 and 18 byte-identical) was independently re-reviewed on 2026-11-06: decoded-frame comparison with the backup original shows changes only inside one box (x 373-1150, y 519-765: the Codex cwd header and footer tail) in every frame, 13 keyframes plus edge crops show no path fragment or seam. Cost and Stats shows a floating ACCOUNT NOTICE REDACTED box briefly (already in the original) and Agent Activity a labelled status redaction. Originals are in the maintainer backup folder. |
| 10 Mixed Splits, 16 Agent from Line | Historical, link only | 2026-11-06 keyframe review (16 keyframes each): masking judged infeasible because the login-expiry notice and path fragments (Mixed Splits), or the scratch path in the goal text, the Codex footer path, a wall-clock time and the title-inference error (Agent from Line), appear in several shifting layouts and scrolling text. Not re-recorded. |
| 26 Convert Session | Historical, link only | 2026-11-06 keyframe review (16 keyframes): scratch paths with the username, session ids and wall-clock times (12:24 PM, 12:25 PM) scroll through the conversion log, the pane title and the Codex footer, so a static pixel mask cannot cover them reliably. Not re-recorded. |
| 14/07 Progress Monitor, 17/10 Workspace Search | Historical, link only | Scratch-path text is visible. Not masked and not re-recorded; the 2026-11-05 review stands and these two were not re-viewed on 2026-11-06. |

`14-chatroom-limit-preview.gif` is an orphan file from 2026-09-27 that no page references; it was not reviewed. Blockers: Contextual Titles has no Codex pane until a working Codex login or key exists after the usage limit resets (2026-11-10); Snapshot Resume and Agents Survive Reboots need a quiet machine, a quota-free account, masks and the lane's AI restructure disabled (and Codex after 2026-11-10); Mixed Splits, Agent from Line, Convert Session, Progress Monitor and Workspace Search each need a re-record or pixel masking.
