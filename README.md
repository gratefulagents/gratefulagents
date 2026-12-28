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

![Two runs side by side, one waiting for approval](docs/screenshots/panes.png)
![Reviewing a one-line fix before committing](docs/screenshots/review.png)

[Releases](https://github.com/gratefulagents/gratefulagents/releases) · [Build from source](AGENTS.md#the-app) · [Self-host](deploy/chart) · [GPL-3.0-only](LICENSE)
