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

## Use your Mac across apps

On macOS 15.2 or later, choose **This Mac** and a model that can see images.
To skip the picker, turn on **Settings → Computer Use → Automatic desktop
access** once. This also enables **Desktop sharing**. Use **Set Up…** to allow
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

**Test Desktop** or **Test Window** in Settings checks one image locally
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
