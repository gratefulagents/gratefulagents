# gratefulagents

Run coding agents side by side on your Mac or in your own Kubernetes cluster.
Sign in with ChatGPT or Claude Code, give each run a task, then review the diff and commit.

## Install on a Mac with Apple silicon and macOS 12 or later

```sh
curl -fsSL https://github.com/gratefulagents/gratefulagents/releases/latest/download/install.sh | bash
```

The app isn’t notarized. The [installer](deploy/mac/install.sh) checks the download,
clears quarantine only on the new app and opens it from `~/Applications`.
Run it once. The app offers signed updates when they’re ready.

## Ask about a Mac window

On macOS 15.2 or later, open **Settings → Computer Use** to turn sharing on
or off, check Mac permissions, or limit sharing to **Guide only** by turning
off **Offer control when sharing**. **Test Window** checks one window you
choose and discards the image locally. It never contacts a model.

Choose **This Mac** and a model that can see images. Click **Share Window**
beside the message box, choose guidance or control, and write your request.
**Send** opens the Mac picker. Cancel to keep the draft without sending it.
If you’re starting in a separate copy, start the run before using the button.

You can also just type a request and let the agent ask to share. No
microphone or separate sign-in is needed. For example:

- “Show me where to change the zoom in Preview. Point to it without clicking.”
- “Open Calculator and use its buttons to work out 84 × 19. Check the display.”
- “Preview how you’d do this in my app, without sending any input.”

Confirm the app to open, if needed. When the agent asks to see a window,
choose it in the macOS picker. **Guide only** lets the agent look and draw
on the window, but not send input. Control also lets it click, drag, scroll,
type and use keyboard shortcuts. It tries to leave your pointer alone.
macOS may ask you to allow Accessibility for gratefulagents. The reviewer
checks input against the window. You confirm the exact text before typing,
and shortcuts such as Return and ⌘W need your approval.

**Hide private information first.** The selected window, even when covered,
goes to the run’s provider for the agent and its reviewer. The agent gets a
fresh picture after each step, not a recording. Pictures and the text of a
typing action aren’t saved in the chat. Messages, answers and descriptions
of steps are saved as usual. Never share credentials or password windows.

While sharing, the model can use only the window and its task plan. It can
end sharing before returning to coding. Use **Stop** on the floating bar or
stop the run. Pressing Esc twice quickly also works when macOS lets the app
hear it. Sharing ends with the turn, when you close the window or quit
gratefulagents, or after 15 minutes. It doesn’t follow you into another
window. Apps that reject background input, secure fields and windows that
can’t be identified safely may need you to take over.

Inspired by [Freefall](https://github.com/walidboulanouar/freefall). The
window tools run inside gratefulagents, without installing Freefall or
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
