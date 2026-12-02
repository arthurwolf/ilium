# Demo gallery

Recorded demonstrations of Ilium. Each animated GIF is stored in [`assets/demos/`](../../assets/demos/) and followed by a link to the relevant feature guide. The project [README](../../README.md) also shows these demos.

## Contents

- [Find the agent waiting for your answer](#find-the-agent-waiting-for-your-answer)
- [Let Ilium group agents working on the same thing](#let-ilium-group-agents-working-on-the-same-thing)
- [Open a terminal or change settings by voice](#open-a-terminal-or-change-settings-by-voice)
- [Find panes by what they’re working on](#find-panes-by-what-theyre-working-on)
- [Send a failed check straight to a review agent](#send-a-failed-check-straight-to-a-review-agent)
- [See what an agent session cost](#see-what-an-agent-session-cost)
- [See who finished and who needs approval](#see-who-finished-and-who-needs-approval)
- [Keep two agents, a terminal and an editor in one view](#keep-two-agents-a-terminal-and-an-editor-in-one-view)
- [Copy one cell from a terminal table](#copy-one-cell-from-a-terminal-table)
- [Line up follow-ups while an agent is still working](#line-up-follow-ups-while-an-agent-is-still-working)
- [Let a background job report back to the agent](#let-a-background-job-report-back-to-the-agent)
- [Find the same word in shell history, agent output and files](#find-the-same-word-in-shell-history-agent-output-and-files)
- [See whether an agent’s goal is running or paused](#see-whether-an-agents-goal-is-running-or-paused)
- [Recover an agent’s saved note after a restart](#recover-an-agents-saved-note-after-a-restart)
- [Preview 13 animated terminal backgrounds](#preview-13-animated-terminal-backgrounds)
- [Send a command to a pane five seconds from now](#send-a-command-to-a-pane-five-seconds-from-now)
- [Make more room for the terminal or the tree](#make-more-room-for-the-terminal-or-the-tree)
- [Choose a microphone and model for voice control](#choose-a-microphone-and-model-for-voice-control)
- [Choose how Ilium names panes and responds to events](#choose-how-ilium-names-panes-and-responds-to-events)
- [Move a running terminal without interrupting it](#move-a-running-terminal-without-interrupting-it)
- [Ask a whole group for updates without disturbing approvals](#ask-a-whole-group-for-updates-without-disturbing-approvals)
- [Move a task card and see the change in Markdown](#move-a-task-card-and-see-the-change-in-markdown)
- [Turn a TODO line into a task for Codex](#turn-a-todo-line-into-a-task-for-codex)
- [Disconnect while Claude works, then return to the result](#disconnect-while-claude-works-then-return-to-the-result)
- [Preview a Markdown edit and verify it on disk](#preview-a-markdown-edit-and-verify-it-on-disk)
- [Let one local model review another model’s answer](#let-one-local-model-review-another-models-answer)
- [Answer a recurring confirmation prompt automatically](#answer-a-recurring-confirmation-prompt-automatically)
- [Reopen your project tree after a session restart](#reopen-your-project-tree-after-a-session-restart)
- [Give an agent its own Git branch and checkout](#give-an-agent-its-own-git-branch-and-checkout)
- [Switch between Claude and Codex with the conversation intact](#switch-between-claude-and-codex-with-the-conversation-intact)
- [Let two projects take turns using one shared resource](#let-two-projects-take-turns-using-one-shared-resource)
- [Recording provenance and review limits](#recording-provenance-and-review-limits)

## Find the agent waiting for your answer

![Two agents need answers. Read the second question in the queue, then open its pane to see the choices.](../../assets/demos/27-attention-queue.gif)

Two real Claude sessions are waiting for an answer in a staged workspace. The three views follow the same question from the queue into its pane. Explained in [Attention queue](attention-queue.md).

### Attention queue at your own pace

1. **Find the waiting agents.** Click **[+]** beside **Next: needs you** below the tree. Each card is a pane waiting for your attention.

   ![The queue lists two questions from separate Claude panes.](../../assets/demos/attention-step-1.png)

2. **Read the second card.** The agent wants to know which museum gallery to open first. You can read its question here before switching panes.

   ![The second card previews the Apollo samples and Rovers choices.](../../assets/demos/attention-step-2.png)

3. **Click the second card to open its pane.** The same choices appear in the agent’s prompt, where you can answer.

   ![The waiting agent asks which gallery to open first and shows the two choices.](../../assets/demos/attention-step-3.png)

## Let Ilium group agents working on the same thing

![Watch Ilium group atlas work together, separate the coffee fund, and give agent panes descriptive titles.](../../assets/demos/01-ai-tree.gif)

Three real Claude sessions start in a flat group. Ilium uses OpenAI inference to group atlas work and the coffee fund by topic, and the titles describe the individual tasks. The isolated workspace and prompts are staged. The edit cuts the waits between rearrangements. Explained in [Titles and instructions](titles-and-instructions.md).

## Open a terminal or change settings by voice

![Six spoken commands open a terminal, open Settings and Triggers, close Settings and the terminal, then stop voice mode.](../../assets/demos/02-voice-control.gif)

The isolated capture uses a real OpenAI Realtime session and synthesized speech played into a virtual microphone. Each caption quotes a command and shows its resulting screen. Setup and waits between commands are cut. Explained in [Voice](voice.md).

## Find panes by what they’re working on

![Ilium titles one terminal DEPARTMENT LIST and an agent MOTH ADOPTION. The manually named Stamp desk stays as typed.](../../assets/demos/03-contextual-titles.gif)

A local Ollama model generates titles from shell output and an agent prompt. The close-ups show DEPARTMENT LIST and MOTH ADOPTION alongside the manually named Stamp desk. Two real Claude panes appear in the capture. Setup and detection waits are cut. Explained in [Titles and instructions](titles-and-instructions.md).

## Send a failed check straight to a review agent

![Click the split arrow to paste the checker output into Codex for review before sending.](../../assets/demos/05-screen-transfer.gif)

The upper pane runs a haiku checker. Clicking the down arrow on the divider copies the screen into the lower Codex prompt for review. The edit shows the unsent prompt, and local paths are outside the close-ups. Explained in [Panes and layout](panes-and-layout.md).

## See what an agent session cost

![Open Costs and Stats for model usage, recorded spend, turn timing and provider rate limits.](../../assets/demos/06-cost-and-stats.gif)

The close-ups show usage and recorded cost for a retained Claude session, turn timing on Activity, and a rate limit on a retained Codex session whose transcript records no cost. The replay uses retained sessions, and unrelated account and path information is omitted. Explained in [Agent cost](agent-cost.md).

## See who finished and who needs approval

![See an unread finished turn, an agent blocked on approval, and the finished agent’s output.](../../assets/demos/08-agent-activity.gif)

The tree shows Audit finishing and Permits waiting for approval. Hover to see the approval explanation, or open Audit to clear its unread bell and read the output. The isolated capture uses real Claude and Codex agents with staged pane names. Account and path details are outside the crops. Explained in [Agent monitoring](agent-monitoring.md).

## Keep two agents, a terminal and an editor in one view

![Select a terminal, editor and two agent panes for one split, then return to the same layout after visiting another pane.](../../assets/demos/10-mixed-splits.gif)

The split picker selects a terminal, editor and two agent panes. See the resulting four-pane workspace, then the same split after returning from another terminal. Account and path lines are masked. Explained in [Panes and layout](panes-and-layout.md).

## Copy one cell from a terminal table

![Select the recalled ingredient’s lot code with Smart Copy and paste only that code into Codex.](../../assets/demos/11-smart-copy.gif)

Click **Smart copy** above the pane, then click the lot code cell for Aurora vinegar. Paste the result to see only the code in the Codex prompt. The model wait is cut, and identifying details are masked or cropped out. Explained in [Smart Copy](smart-copy.md).

## Line up follow-ups while an agent is still working

![Queue two follow-ups for Claude. Ilium sends each one after the preceding turn finishes.](../../assets/demos/13-prompt-queue.gif)

Claude is writing questions when follow-ups for answers and grading are queued. The tree shows a waiting prompt. After the questions finish, Ilium sends the answers prompt, then sends the grading prompt after the answers finish. The edit cuts the waits between real Claude turns. Explained in [Automation](automation.md).

## Let a background job report back to the agent

![Inspect a running background job, watch the progress bar after Claude ends its turn, then see the completed result delivered to Claude.](../../assets/demos/14-progress-monitor.gif)

A task icon explains what Ilium is monitoring. The bar advances after Claude ends its turn, and Ilium delivers the final ten-card count to Claude. The close-ups omit setup and command lines. Explained in [Automation](automation.md).

## Find the same word in shell history, agent output and files

![Search for retry across terminal history, agents and files. Jump to the matching terminal output or open the editor at the matching line.](../../assets/demos/17-workspace-search.gif)

Click **Search** below the tree and type `retry`. Results come from terminal history, agent output and a file. The edit shows jumping to the terminal match and the file match. The local path in the file result is masked. Explained in [Panes and layout](panes-and-layout.md).

## See whether an agent’s goal is running or paused

![Pause and resume a real Codex goal. The goal icon changes in the tree, and its tooltip explains why.](../../assets/demos/22-goal-indicators.gif)

The target icon marks the active goal. After /goal pause, a pause icon and its tooltip show the new state. The target reappears after /goal resume. Setup and waits are cut, and local paths and account notices are outside the close-ups. Explained in [Agent monitoring](agent-monitoring.md).

## Recover an agent’s saved note after a restart

![A local fixture saves a note and recovers it after an isolated Ilium server restart. The restart simulates a reboot.](../../assets/demos/24-agents-survive-reboots.gif)

A local fixture saves “Blue lantern remains lit.” After the isolated Ilium server stops and relaunches, the resumed fixture reads the same note. The middle card marks the simulated reboot. No provider or machine reboot is involved. Explained in [Session recovery](session-recovery.md).

## Preview 13 animated terminal backgrounds

![Open Settings, choose Animations, and preview 13 moving backgrounds including moonlit water, 3D pipes and window sunlight. Contrast is raised for the gallery.](../../assets/demos/26-animations.gif)

The clip opens on Settings → Animations and shows all 13 full-screen previews retained from the original capture. The edit removes navigation between scenes, shortens each preview and raises contrast so the terminal artwork is visible at gallery size. Explained in [Animations](animations.md).

## Send a command to a pane five seconds from now

![Schedule ping for five seconds later. The local terminal fixture receives the line once.](../../assets/demos/04-scheduled-input.gif)

Open Schedule keystrokes, enter a five-second delay and type `ping`. The last close-up shows the echo fixture receiving it. The edit selects the terminal take from the original recording and cuts the countdown. Explained in [Automation](automation.md).

## Make more room for the terminal or the tree

![Choose tree width and padding, find keyboard bindings, and adjust an animated background.](../../assets/demos/07a-settings-tour-a.gif)

Four close-ups from Settings show tree sizing, padding previews, keyboard bindings and animation controls. The edit skips scrolling between pages. Explained in [Settings](settings.md).

## Choose a microphone and model for voice control

![Find voice input and output settings, reset planning, the inference provider picker and the voice instruction editor.](../../assets/demos/07b-settings-tour-b.gif)

The four close-ups show device selection, reset-time display, provider selection and the voice instruction editor. Provider credentials are unconfigured in the capture. Explained in [Settings](settings.md).

## Choose how Ilium names panes and responds to events

![Configure automatic titles, event triggers, replies to terminal text, and agent setup instructions.](../../assets/demos/07c-settings-tour-c.gif)

The close-ups show title examples, automation events, the entry point for text triggers, and setup scopes for Chatroom and Progress instructions. The edit skips scrolling between pages. Explained in [Settings](settings.md).

## Move a running terminal without interrupting it

![Move the Tests terminal into the Exhibits group while its local heartbeat keeps running.](../../assets/demos/09-pane-tree.gif)

Drag **Tests** onto the **Exhibits** group. In the recording, Tests appears above Build. The heartbeat in the final shot shows the same local fixture process running after the move. Setup is cut. Explained in [Panes and layout](panes-and-layout.md).

## Ask a whole group for updates without disturbing approvals

![Ask a group for updates from its idle agents while an agent awaiting approval stays on its approval prompt.](../../assets/demos/12-ask-for-update.gif)

Choose **Ask for status update** in the group menu. The edit shows a reply from an idle agent and the unchanged approval dialog in another pane. Agent names are staged, and local paths and status lines are outside the crops. Explained in [Agent monitoring](agent-monitoring.md).

## Move a task card and see the change in Markdown

![Drag Add retry into Doing, check it off, add a note, then see the changes saved in Markdown.](../../assets/demos/15-kanban.gif)

Drag **Add retry** into Doing, check it off and type a note. Opening the backing Markdown file shows the checked item and note in the Doing section. The capture uses an isolated board fixture. Explained in [Editors and boards](editors-and-boards.md).

## Turn a TODO line into a task for Codex

![Right-click a TODO, pre-fill the task from that line, then see Codex add a missing semicolon.](../../assets/demos/16-agent-from-line.gif)

Right-click the TODO and choose **Create agent from line**. The dialog pre-fills the TODO as the task. The operator chooses Codex, and the final close-up shows the resulting source edit. Setup, local paths and status lines are outside the crops. Explained in [Editors and boards](editors-and-boards.md).

## Disconnect while Claude works, then return to the result

![Detach to the shell, see the file count rise while Ilium is detached, then reattach and read the finished turn.](../../assets/demos/18-detach-reattach.gif)

The client detaches while Claude keeps writing. The shell reports the session running and shows the file count rise before reattaching. The same Claude turn finishes all 24 files. Setup and the remaining work time are cut. Explained in [Panes and layout](panes-and-layout.md).

*Keyboard shortcut for detaching: Ctrl+B, then d.*

## Preview a Markdown edit and verify it on disk

![Add a word in Markdown Source, see it in Rendered view, then find the same word in the saved file.](../../assets/demos/19-markdown-editor.gif)

Add “grumpily” to the sentence, click **Save** above the text, then click **Rendered**. The final close-up shows a terminal search finding the edit on disk. The capture uses a staged document. Explained in [Editors and boards](editors-and-boards.md).

## Let one local model review another model’s answer

![A local planner posts a garden tip. A second local model reads it and replies. Chatroom shows both messages.](../../assets/demos/20-chatroom.gif)

A script posts actual local model output to Chatroom. The second model receives the first answer as input and replies “Safety.” The final frame shows both messages. The edit skips generation waits. Explained in [Automation](automation.md).

## Answer a recurring confirmation prompt automatically

![Set a trigger that matches an agent’s confirmation question and sends the configured reply.](../../assets/demos/21-text-triggers.gif)

The staged workflow matches “are you sure?” in Claude output and sends the configured reply. Claude then writes the notice file. The edit cuts the setup and wait between the rule and its match. Explained in [Automation](automation.md).

## Reopen your project tree after a session restart

![After an isolated server restart, the project tree and saved agent pane reappear. A local fixture resumes with its saved note.](../../assets/demos/23-snapshot-resume.gif)

The project tree returns after an isolated Ilium server restart. Opening the restored pane shows a local fixture resuming with its saved note. The edit uses the same capture as the simulated reboot demo, with the pane tree in view. Fixture session details are masked. Explained in [Session recovery](session-recovery.md).

## Give an agent its own Git branch and checkout

![Ilium creates a worktree through its native workflow and starts a local fixture in an isolated demo project](../../assets/demos/25-worktree-agent.gif)

Right-click the project and choose **New agent**. Pick a provider, select **In new worktree…**, then create the agent. The second close-up shows the new branch, `agent/task`, under the agent in the tree. The edit cuts directly from the dialog to the result. The original capture used a real worktree and a local fixture in an isolated demo project. Explained in [Worktrees](worktrees.md).

## Switch between Claude and Codex with the conversation intact

![Convert Claude to Codex and back. Both sessions recall the fictional lighthouse mascot from the imported conversation.](../../assets/demos/26-convert-session.gif)

The conversion dialog shows Ilium reading the Claude transcript. Codex recalls the fictional lighthouse mascot, then Claude recalls it after the return conversion. The edit uses real sessions and crops account, path and session details out of the selected frames. Explained in [Session recovery](session-recovery.md).

## Let two projects take turns using one shared resource

![Project A holds a shared slot, project B queues, B takes over after A releases, and B frees the slot.](../../assets/demos/28-resource-queue.gif)

The resource panel shows the reservation, the waiting project, the handoff and the empty queue after release. Both projects use isolated local fixtures. The close-ups omit the request identifiers and project paths elsewhere in the panel. Explained in [Shared resource queues](resource-queues.md).

## Source recordings before the December gallery edit

The gallery above shows shortened edits from the source recordings documented below. The hashes and alias comparisons in this section describe the earlier assets and review evidence through 2026-11-06. The recording date in the Git history is the last asset change, not necessarily the date of capture or proof that the recording represents the current build. Matching aliases are separate files in the same `assets/demos/` directory; equal hashes establish byte equality at this check, not independent capture evidence.

A coding agent inspected overview contact sheets for all 31 files. Those are sampled frames: they do not establish every action, provider identity, timing, outcome or complete visual acceptance. Recheck the asset hash and the affected evidence after any replacement or re-render.

A coding agent reviewed all 699 decoded frames of the Resource Queue replacement, SHA-256 `dc0b1a994610b6296ae3d66d6073e0a89bdaab2b1ae6b168904c38502fc784d2`. Isolated status readbacks identify distinct projects and record ownership, queueing, handoff and final release. The participants are local fixtures; the recording uses captions and path redactions and makes no provider calls.

The original provider-transcript archive manifest records 102 distinct missing source paths for 97 session IDs (41 Claude and 56 Codex). All 102 exact indexed paths were absent when checked on 2026-11-03. This is an aggregate of the original manifest, not proof that no equivalent transcript exists elsewhere; no missing identifiers are reconstructed here.

| Gallery GIF | Matching alias | Last asset change | SHA-256 |
| --- | --- | --- | --- |
| `27-attention-queue.gif` | None | 2026-11-05; timestamp masked | `c7e9b204333e70ccc5cad94cfbbd87deef6c772ca34da86c46585ff509cdea96` |
| `01-ai-tree.gif` | `12-ai-tree.gif` | 2026-11-05; re-recorded with real agents and OpenAI gpt-4.1 | `2beff5bab90956accc99f85245a9c77e5925df100fbd87148ee49f5ae7f22f31` |
| `02-voice-control.gif` | `22-voice-control.gif` | 2026-11-05; re-recorded with OpenAI Realtime and synthesized speech | `4a306fe0dd48457ce0de0e0d538211c8174dcd0e279407b0e0c00c2b0ce38511` |
| `03-contextual-titles.gif` | `20-contextual-titles.gif` | 2026-11-06; re-recorded with two real Claude Code panes | `9a39847a9b20a159e673d7158efa22d5a9b8316e0128bc1be00d1b14fff0e48b` |
| `05-screen-transfer.gif` | `18-screen-transfer.gif` | 2026-11-05; privacy-masked | `4812c05310aa789b44b1ee84b3ef140e0567243c4099f903432597c9027627fc` |
| `06-cost-and-stats.gif` | `23-cost-and-stats.gif` | 2026-11-05; privacy-masked | `45251571e9294d48c27f2b78f5adda10782bff3ff40c9de9e2f881a38ec78ffb` |
| `08-agent-activity.gif` | `01-agent-activity.gif` | 2026-11-05; privacy-masked | `552b9dd3abc26f1ecaa0a8116d31ba505f41bbc7db3f450e6e004319ce74e981` |
| `10-mixed-splits.gif` | `03-mixed-splits.gif` | 2026-10-30 | `b5b9bfadf4f38c5f423e2b0a531bbc5a96a4789426498d4d4b48cb1a5d8b45d7` |
| `11-smart-copy.gif` | `04-smart-copy.gif` | 2026-10-30 | `7924d3c4085d25450c742ad5b6e64b44650b9befe69812405cb4c03b25093d57` |
| `13-prompt-queue.gif` | `06-prompt-queue.gif` | 2026-10-31 | `6992ce97e186233d367a49087c2cf13fead5dfe5ac175ea70fa44460859e936c` |
| `14-progress-monitor.gif` | `07-progress-monitor.gif` | 2026-10-30 | `3eca3c1b8b4dc2e5f91ab0f6b8b67c3fe5e5917274f65b6e3a598cd783255f22` |
| `17-workspace-search.gif` | `10-workspace-search.gif` | 2026-10-30 | `4760941409b9c35883e740799b32647563686254a0b9f2bf1c1dce3de3786fe0` |
| `22-goal-indicators.gif` | `17-goal-indicators.gif` | 2026-10-30 | `f57dc9d67fcb85ddd7a21b41019ea6189e5c4f153a61105bb01a0d20da7ff3fa` |
| `24-agents-survive-reboots.gif` | `19-snapshot-resume.gif`, `23-snapshot-resume.gif` | 2026-10-26; working file updated | `7c24d61380e6c6bf49b23b0d45a209473590066be4eda305f9ef05db5eee1e78` |
| `26-animations.gif` | None | 2026-11-05; re-recorded, scenes 5 and 9 cut | `83f4db21b2313e5653c6375d50641641c133acdf6c6a5149459ade5ce5d7f420` |
| `04-scheduled-input.gif` | `15-scheduled-input.gif` | 2026-11-05; captions retimed | `96e52edeabae056a1acfbebc6b4384ab8ab313acc651288e891b108dcb4ed65a` |
| `07a-settings-tour-a.gif` | `21-settings-tour-a.gif` | 2026-10-30 | `0c078fe5aca220e48c713299b4a0b77deb2fa223a7474689b5473c3de2cecb9e` |
| `07b-settings-tour-b.gif` | `21-settings-tour-b.gif` | 2026-10-30 | `9b086a03958d279cf0ff2afbeee56de77554d7f63b3a5c49b7508c24f7aa8ce4` |
| `07c-settings-tour-c.gif` | `21-settings-tour-c.gif` | 2026-11-05; privacy-masked | `77132acf126048c94b6ff0435f0085086e16e4ad7e644c800d9347694a5755a9` |
| `09-pane-tree.gif` | `02-pane-tree.gif` | 2026-10-30 | `1b2894cf6059ade922c615ed070c70b291415023ffccaa4dad93038d096e9c5e` |
| `12-ask-for-update.gif` | `05-ask-for-update.gif` | 2026-11-05; privacy-masked | `312ad6ca9bc7963cae40216a845b9d6b556e56716f93577e3b7529629d743f5f` |
| `15-kanban.gif` | `08-kanban.gif` | 2026-11-05; privacy-masked | `47fa52861624d0eee39ffe992202c0b795bad9231bd377b4551bf2e94b39f3bb` |
| `16-agent-from-line.gif` | `09-agent-from-line.gif` | 2026-10-30 | `77d3edb861067a3b15927494fa1f11d71876bd9c2541bc4472bdba2667574df3` |
| `18-detach-reattach.gif` | `11-detach-reattach.gif` | 2026-10-30 | `5110603b06dc3dc8c856be745c8204924e0ea3e9c2278354ae2a821e6ca26139` |
| `19-markdown-editor.gif` | `13-markdown-editor.gif` | 2026-10-30 | `c08e3ed6558b85a2769f714bb31db076a64b5934c4f4d316f6328127d7d9ccc5` |
| `20-chatroom.gif` | `14-chatroom.gif` | 2026-11-05; prompt masked | `ed59a501a39d02e85cb7412eb5a4f9ad9b433226255dabd9db362f82aa5c01ff` |
| `21-text-triggers.gif` | `16-text-triggers.gif` | 2026-10-30 | `461bb2c548b75bc4226cc693b60619cc5be33084f3525bc7767f24774721d236` |
| `23-snapshot-resume.gif` | `19-snapshot-resume.gif`, `24-agents-survive-reboots.gif` | 2026-10-26; working file updated | `7c24d61380e6c6bf49b23b0d45a209473590066be4eda305f9ef05db5eee1e78` |
| `25-worktree-agent.gif` | None | 2026-10-31; working file updated | `491060abd123dbf8a9d069c204d23b98f52ffd9941d6be40361807509bc0f1f6` |
| `26-convert-session.gif` | None | 2026-11-04; redaction corrected | `d66428fee7441b36c69eb28b933670e01252a429f3c509b63ad0b6073de0b89b` |
| `28-resource-queue.gif` | None | 2026-11-04 | `dc0b1a994610b6296ae3d66d6073e0a89bdaab2b1ae6b168904c38502fc784d2` |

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

Updated 2026-11-06 (round 4): Contextual Titles was re-recorded and the Screen Transfer re-mask passed an independent review; the rows for Snapshot Resume, Mixed Splits, Agent from Line, Convert Session, Progress Monitor and Workspace Search record the 2026-11-06 attempts or reviews. Their files are unchanged.

Status of each gallery GIF after the 2026-11-05 keyframe review pass. "Refreshed" means re-recorded or edited on the current build with review evidence; "historical" means not refreshed, with the reason; "not embedded" means the GIF is linked, not shown, because the review found private text. Review standard: about 10 to 20 keyframes per GIF as contact sheets plus crops; no GIF was reviewed frame by frame, and decoded-frame comparison was used only to prove mask edits. The 102 missing original provider-session paths remain unrecovered and are not reconstructed.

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
| 02/22 Voice Control | Refreshed 2026-11-05, SHA-256 `4a306fe0dd48457ce0de0e0d538211c8174dcd0e279407b0e0c00c2b0ce38511` | Real OpenAI Realtime take (gpt-realtime-2.1) with synthesized speech into a virtual microphone; six commands, each confirmed in the server log; 16 keyframes reviewed by the producer and an independent reviewer; the cut waits are not marked on screen. Supersedes the Vosk three-action recording. Recorded on a build with the uncommitted capture-gating fix. |
| 03/20 Contextual Titles | Refreshed 2026-11-06, SHA-256 `9a39847a9b20...e48b` | Two real Claude Code panes plus a shell, local Ollama qwen3:8b titles; Codex not recorded (usage limit until 2026-11-10, key returned 401), disclosed. Harness green with 32 of 33 checks; provider_spend_measured failed because the run could not be priced in dollars (16268 raw tokens, 6068 fresh). 16 keyframes by an independent reviewer: whole UI visible, captions match, short alias path only; the Claude banner shows the plan label "Claude Ultra". Cuts: boot and a 45 s wait (captioned). The earlier round-3 "exit code 3" was the preflight Ollama check timing out under load, not Ilium detection. |
| 01/12 AI Tree | Refreshed 2026-11-05, SHA-256 `2beff5bab90956accc99f85245a9c77e5925df100fbd87148ee49f5ae7f22f31` | Real Claude Code agents and a real gpt-4.1 restructure; 16 keyframes reviewed by the producer and an independent reviewer; the status bar shows "empty - skipped" for the first 30 seconds; the final caption names the model but the frame shows no model name (the claim rests on the server log of the take). |
| 19/23 Snapshot Resume, 24 Agents Survive Reboots | Historical fixture (one shared file, SHA-256 `7c24d61380e6...1e78`) | Not replaced. Re-attempted 2026-11-06 with one real Claude agent without nice-19 on a machine at load 35-56. The real recording worked (server replaced, live `claude --resume`, Claude recalled its hidden code), but the rendered candidate was rejected on keyframe review: status-bar error text, a scratch path in the banner, a weekly-quota notice, and a transient "Claude unavailable" row after the restart. Not published. A re-record needs the lane's AI restructure disabled, a quota-free account, masks for the path and a quiet machine. Reboot card simulated; idle cuts and caption holds are editorial. |
| 05 Screen Transfer, 06 Cost and Stats, 07c settings tour C, 08 Agent Activity, 12 Ask for Update, 15 Kanban | Refreshed 2026-11-05, privacy-masked | Local scratch paths, account notices and title-inference error text were masked frame by frame (decoded-frame comparison with the originals confirms only the masked rows changed); 7 to 12 keyframes each reviewed by the producer and an independent reviewer. The first Screen Transfer mask missed a path fragment under the arrow animation in about 100 frames; it was re-masked and rechecked. The re-mask (SHA-256 `4812c05310aa...27fc`, 452 frames, 05 and 18 byte-identical) was independently re-reviewed on 2026-11-06: decoded-frame comparison with the backup original shows changes only inside one box (x 373-1150, y 519-765: the Codex cwd header and footer tail) in every frame, 13 keyframes plus edge crops show no path fragment or seam. Cost and Stats shows a floating ACCOUNT NOTICE REDACTED box briefly (already in the original) and Agent Activity a labelled status redaction. Originals are in the maintainer backup folder. |
| 10 Mixed Splits, 16 Agent from Line | Historical, link only | 2026-11-06 keyframe review (16 keyframes each): masking judged infeasible because the login-expiry notice and path fragments (Mixed Splits), or the scratch path in the goal text, the Codex footer path, a wall-clock time and the title-inference error (Agent from Line), appear in several shifting layouts and scrolling text. Not re-recorded. |
| 26 Convert Session | Historical, link only | 2026-11-06 keyframe review (16 keyframes): scratch paths with the username, session ids and wall-clock times (12:24 PM, 12:25 PM) scroll through the conversion log, the pane title and the Codex footer, so a static pixel mask cannot cover them reliably. Not re-recorded. |
| 14/07 Progress Monitor, 17/10 Workspace Search | Historical, link only | Scratch-path text is visible. Not masked and not re-recorded; the 2026-11-05 review stands and these two were not re-viewed on 2026-11-06. |

`14-chatroom-limit-preview.gif` is an orphan file from 2026-09-27 that no page references; it was not reviewed. Blockers: Contextual Titles has no Codex pane until a working Codex login or key exists after the usage limit resets (2026-11-10); Snapshot Resume and Agents Survive Reboots need a quiet machine, a quota-free account, masks and the lane's AI restructure disabled (and Codex after 2026-11-10); Mixed Splits, Agent from Line, Convert Session, Progress Monitor and Workspace Search each need a re-record or pixel masking.
