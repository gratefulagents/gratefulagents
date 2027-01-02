# gratefulagents

Run coding agents side by side on your Mac or in your own Kubernetes cluster.
Sign in with ChatGPT, Claude Code or GitHub Copilot, give each run a task, then review the diff and commit.

## Install on a Mac with Apple silicon and macOS 12 or later

```sh
curl -fsSL https://github.com/gratefulagents/gratefulagents/releases/latest/download/install.sh | bash
```

The app isn’t notarized. The [installer](deploy/mac/install.sh) checks the download,
clears quarantine only on the new app and opens it from `~/Applications`.
Run it once. The app offers signed updates when they’re ready.

## Work on a project

Click **+** beside **Projects** to name a project, even before its first run.
You can also open an existing folder or repository in the sidebar and save a
name under **Workspaces**. Add folders on this Mac or repositories on your
server, or none at all: **New run without a folder** is for work that needs no
files. Local and cloud projects stay separate.

Each workspace belongs to just one project. Adding it brings its existing runs
and automations into the overview. Copies follow their original folder; all
branches of a repository belong together. You can remove an unused workspace
without deleting any files. One with runs stays put to keep its history private.

In **Context**, write a brief, save decisions, and pin paths or public HTTPS
links. These notes stay out of Git. Runs get the brief and an index of decisions
and references with their next turn. The model can ask for a full decision.
Don’t put secrets in the notes.

Ask the project conversation what changed or give it work to split up. It can
read reports and conversations across workspaces, not edit files. The reviewer
checks each task, follow-up and stop against what you asked for, and asks you
when that isn’t clear. Only you can approve a change to the notes. With multiple
workspaces, each new task names one. Up to four workers can be active at a time.
Each gets its own conversation, permission checks, and a fresh Git worktree from
`HEAD` on your Mac or a clone of the selected branch in the cloud. Uncommitted
edits don’t come along. When one ends, the conversation tells you what came of
it. You can open and steer any worker directly. Sharing notes doesn’t share
access to other workspaces’ run histories or command permissions.

Under **Workspaces** you can also:

- **Choose its connectors.** Its runs then use only those. If you have several
  accounts at a service, pick **Connect another account…** in its menu under
  **Plugins**, then choose the right one for each project.
- **Connect a Slack app of its own**, also in another Slack workspace.
  [How it works](docs/slack.md#give-a-project-its-own-slack)
- **Archive it.** It leaves the sidebar, and its automations and Slack rest until
  you restore it. You can delete a project once it has no runs.

[Automations](docs/automations.md) can start runs in a project or write to its
conversation.

If you run your own cluster, update all server replicas and runners before using
project conversations. Older versions treat them like ordinary runs.

## Use your Mac across apps

On macOS 15.2 or later, choose **This Mac** and a model that can see images.
To skip the picker, turn on **Settings → Computer Use → Automatic desktop
access** once. This also enables **Desktop sharing**. Use **Set up…** to allow
gratefulagents under **Privacy & Security → Screen & System Audio Recording**,
then quit and reopen it. For control, also allow **Accessibility**.

Now just type what you want. The reviewer checks your request before the
app shares any images, then checks each input, including shortcuts and the
exact text to type. It can allow or deny the action, or ask you if it’s
unclear or hard to undo. Opening an app by name doesn’t share your screen.
Automatic access is off by default and applies only to messages you send
from the Mac app to start a turn, not queued messages, phone requests,
Slack or scheduled runs. Turning it off stops an automatic share.

To choose what to share yourself, click **Share Screen** beside the message
box. This overrides automatic access for that turn:

- **Desktop** lets the agent work across apps and displays without a window
  picker. First turn on **Settings → Computer Use → Desktop sharing**.
  Allow Screen Recording as above. No audio is captured. With Desktop selected,
  **Send** shares your desktop for this turn, starting on the main display.
- **One window** opens the Mac picker when you send. This works without
  Screen Recording. Cancel the picker to keep your draft without sending it.
  Sharing one window never gives access to the desktop.

**Test desktop** or **Test window…** in Settings checks one image locally
and discards it without contacting a model.
If you’re starting in a separate copy, send your Mac request after the copy
is ready. The first message that creates the copy doesn’t offer automatic access.

You can also just type a request and let the agent ask to share. No
microphone or separate sign-in is needed. For example:

- “Show me where to change the zoom in Preview. Point to it without clicking.”
- “Compare the totals in Numbers and the PDF in Preview on my other display.”
- “Open Calculator and use its buttons to work out 84 × 19. Check the display.”
- “Preview how you’d do this in my app, without sending any input.”

**Guide only** lets the agent look and draw, but not send input. **Allow
control** also lets it click, drag, scroll, type and use keyboard shortcuts.
Control needs Accessibility permission. Turn off **Offer control when sharing**
to limit sharing to guidance. The reviewer checks input against the image.
With manual sharing, opening an app by name, typing the exact text and
shortcuts such as Return and ⌘W need your approval.

**Hide private information first.** The selected window, even when covered,
or app windows on any connected display can go to the run’s provider for the
agent and its reviewer. Desktop sharing includes windows behind gratefulagents.
It excludes gratefulagents itself, the Dock, menus and recognized password
and security apps. This does not hide secrets in ordinary apps. The agent gets a
fresh picture after each step, not a recording. Pictures and the text of a
typing action aren’t saved in the chat. Messages, answers and descriptions
of steps are saved as usual. Never share credentials or password windows.

While sharing, the model can use only Computer Use and its task plan. It can
end sharing before returning to coding. Use **Stop** on the floating bar or
stop the run. Pressing Esc twice quickly also works when macOS lets the app
hear it. Sharing ends with the turn, when you quit gratefulagents, or after
15 minutes. Closing a picked window ends that share. Changing the display
layout ends a desktop share. Apps that reject background input, secure fields and windows that
can’t be identified safely may need you to take over.

Inspired by [Freefall](https://github.com/walidboulanouar/freefall). The
tools run inside gratefulagents, without installing Freefall or
starting another server.

## Continue a Claude Code conversation

Choose **New run → This Mac → Import from Claude Code**, or press **⌘K** and type
“Claude”. Search by name or folder, choose a conversation, check where you want
to work and click **Import**. If the project moved, choose its new folder or
continue without one.

The app looks in [Claude Code’s local history](https://code.claude.com/docs/en/sessions)
under `~/.claude/projects` (or `$CLAUDE_CONFIG_DIR/projects`). It copies the
text of your messages and Claude’s replies, not files, images, tool activity or
permissions. It leaves the original untouched. Choosing an imported conversation
again opens your copy, without syncing later changes from Claude Code.

Review the conversation and model before you send a follow-up. Only then does
the run send conversation history to the selected model.

## Decide when tools should ask you

The reviewer decides for you whenever it can. It checks commands and edits
outside the sandbox, input to those commands, server tools, web lookups and
computer use. It also checks requests to start, message or stop another run.
In the cloud, GitHub writes go through a separate check. If a write needs
your decision, it stops and the agent gets the reason to ask you before retrying.

You’ll see **Why you’re being asked** separately from the agent’s explanation.
The reason stays with your answer in the run. You can be asked because:

- An instruction requires confirmation, the target or recipient is unclear,
  or a consequential step goes beyond what you authorized. Some computer
  actions, such as sending a message or deleting a file, need confirmation
  even when requested.
- The reviewer couldn’t check the full request, timed out, was unavailable
  or didn’t return a usable decision and explanation.
- The reviewer refused 3 actions in a row or 20 since you last wrote or
  answered. The GitHub check has its own limit of 3 in a row. Project actions
  also need a current, unambiguous request: no retries, no earlier refusal
  for that request and at most 8 automatic reviews per message.

Some choices go straight to you, not to the reviewer. These include changing
your setup or project notes, picking a window and confirming private typing.

In **Settings → Reviewer**, write instructions for all runs and click **Save**.
They apply on this Mac and sync to your connected server. For one folder, put
instructions in `.grateful/reviewer.md` at its root instead. For example:

```md
Allow safe, read-only calls without asking me.
Ask me before each write, including file edits, shell commands that change
files, and changes to external services. If a call both reads and writes, ask.
```

The reviewer reads both when work starts or resumes. A folder can add
precautions but can't relax your settings. Unlike `AGENTS.md`, neither is
added to the coding agent's instructions. Setting either adds a
review before ordinary commands, text typed into them and workspace edits,
so those calls can take longer. Built-in file reads still run directly.
Clear the field and save to remove your personal instructions. Leave both
blank for the usual checks.

These are instructions to a model, not a read-only sandbox. They can't grant
extra access or override safety rules. Your “Always allow” choices still apply.
Don't include secrets.

![Two runs side by side, one waiting for approval](docs/screenshots/panes.png)
![Reviewing a one-line fix before committing](docs/screenshots/review.png)

[Releases](https://github.com/gratefulagents/gratefulagents/releases) · [Build from source](AGENTS.md#the-app) · [Self-host](deploy/chart) · [GPL-3.0-only](LICENSE)
