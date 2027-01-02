# Use Slack with gratefulagents

Use Slack with **This Mac** or **Cloud**. Each can have one connection for all runs, and [a project can have one of its own](#give-a-project-its-own-slack). A connection has one workspace and one owner. The desktop and Slack operate on the same runs at that destination. A gratefulagents server isn’t required for local work.

Start with the owner's DM with the bot. [Draft runs from personal DMs and mentions](#draft-runs-from-personal-dms-and-mentions), channel access, other requesters, direct channel replies, public-message search and Slack Code are all opt-in. See [the design and API research](slack-research.md) for the comparison with engg-operator and ten other harnesses.

## Choose where to send a message

In Slack’s message composer, open **Shortcuts** and search for **Message gratefulagents**. In [a project’s own Slack](#give-a-project-its-own-slack), use **Send to** to choose **Project conversation** or start a **New run** in one of its repositories. Leave the branch blank to use the project’s default for that repository. Outside a project the shortcut opens **New run** directly.

You can also choose **New run** or **Project conversation** in the app’s **Home** tab or the bot’s welcome and help DMs. Replies come to your DMs. Reply in the thread to continue. Picking a destination once doesn’t change where ordinary DMs go.

**Existing Slack apps:** The shortcut still works under its old name, **New gratefulagents run**. To rename it and remove the old starter suggestions, update `features.shortcuts` and `features.agent_view` in your [Slack app manifest](../deploy/slack-manifest.yaml). No new permissions are needed.

## Connect from the Mac

Open **gratefulagents → Settings…** (⌘,) **→ Integrations**. Choose **This Mac** or **Cloud**, then **Connect Slack**. Each shows how its own connection is doing. Check **Accounts** and try a run at that destination first.

- **This Mac** is the default for new setups. It uses your local model sign-in, tools, sandbox and permission reviewer. Only the selected Slack member can direct work. Closing the gratefulagents window or quitting the app leaves `gratefulagents-background` listening while the Mac is awake and online. After a reboot or logout, open gratefulagents to start it again. Messages sent while the Mac is offline are not guaranteed to arrive.
- **Cloud** keeps working while the Mac sleeps. Connect the server in **Cloud** settings, sign in on the server and give it a narrowly scoped GitHub token for private repositories. An existing Cloud-only setup is chosen when you open the page. Cloud also supports teammate proposals when **Send as yourself** is off.

**Use a separate Slack app for each destination, and for each project with its own.** Socket Mode can distribute messages across listeners, so sharing the same app can send tasks to the wrong machine. To move an app to the other destination, disconnect it at the old one first. When you already have an app, the new one is named after its destination or project, such as `gratefulagents-mac` or `gratefulagents-web-shop`, so you can tell them apart in Slack. Choosing the other destination does not transfer runs or credentials.

Setup is a checklist with one step open at a time. **Change** reopens a finished one. Nothing is saved until the last step.

1. **Create a Slack app.** **Create app in Slack** opens Slack with the name and permissions already filled in from [the manifest](../deploy/slack-manifest.yaml). Pick your workspace, then **Next** and **Create**. If your browser or workspace refuses the link, use **Copy the manifest instead**. With an app from before, choose **I already have an app**.
2. **Copy its app token.** On the app’s **Basic Information** page, under **App-Level Tokens**, generate a token with `connections:write` and `authorizations:read`. It starts with `xapp-`. Paste tokens in Settings, never in a chat.
3. **Install it and copy the bot token.** **Open OAuth & Permissions** goes to the app’s page. Choose **Install to Workspace**, allow it and copy the **Bot User OAuth Token**, which starts with `xoxb-`. **Check tokens** tries both with Slack, including Socket Mode, and shows the workspace.
4. **Choose yourself.** Pick your name from the workspace’s members. This person can operate the installation. In a large workspace the list isn’t complete: paste your member ID instead, from your Slack profile under **More → Copy member ID**. A server from before this version asks for the ID too.
5. **Choose what it can work on.** Repositories are optional. Leave the list empty to start each new run in its own empty folder. To work on a project, ask the agent to clone it in your Slack message.
   - For automatic checkout on **This Mac**, tick a recent folder or choose the top folder of a Git repository with at least one commit. Give folders distinct names: Slack’s repository picker uses just the folder name. Each new task gets a detached worktree from the current commit (`HEAD`) or a local branch. Uncommitted edits, untracked files and ignored files aren’t copied. On **Cloud**, choose a repository or type `owner/name`. With several, one is used by default.
   - **Also use it in channels** is optional. Without it the app answers in your DMs only. Invite the bot to a channel first, then **Refresh channels** and tick it, or type its ID. With more than one repository, each ticked channel shows the one its runs work in: choose another there. gratefulagents verifies membership and rejects externally shared channels on save. Answers in channels are drafts for your private review unless you choose otherwise. On Cloud without **Send as yourself**, you can also choose which teammates can ask for work.
   - **More options** has the branch, model, reasoning effort, thread timeout, Slack Code and the user token for `!search`. Choose a model from the accounts signed in at this destination, or type its ID. **Refresh** in the list checks the providers again. Choose a reasoning level for that model or **Model default** to leave it up to the provider.

Choose **Connect Slack**. gratefulagents sends you a DM with the same choices as **Home**.

**Edit settings** lets you rotate tokens and change access without restarting. It opens on what you are most likely to change. Tokens are under **Replace tokens**, where an empty field keeps the saved one. The owner’s user token for `!search` is under **New runs**. This Mac stores Slack tokens and the inbox encryption key in an [owner-only file](../PROVIDERS.md#credentials-on-this-mac), separate from the database. Cloud encrypts its settings with `GRATEFUL_TOKEN_KEY`. Neither returns saved tokens to the form.

**Disconnect Slack** forgets the credentials and drops pending Slack requests at that destination. It doesn't uninstall the app, revoke tokens in Slack, or stop or erase existing runs. Disconnect before changing the owner, app or workspace. Disconnecting the Mac from its cloud server is separate and does not stop Slack.

**Upgrading from Keychain:** The app leaves the old tokens and inbox key in Keychain and doesn't read them. If **This Mac** shows **Needs tokens**, disconnect Slack and connect it again with your tokens. This starts a new inbox and drops waiting requests. Existing runs and the Cloud connection are unchanged.

If Settings says **Managed by your server deployment**, the deployment controls Slack. You can still check its status and test the connection. The deployment override does not erase a setup saved from the app; removing the override can reactivate it. Disconnect the desktop-managed setup before switching to deployment management if you don't want to keep it.

## Give a project its own Slack

A project can have a Slack app of its own, also in another Slack workspace. What you ask there is about that project alone. The connection for all other runs stays as it is.

Open the project and choose **Workspaces → Slack settings…**, or pick the project under **Use it for** in **Settings → Integrations**. Set it up [as above](#connect-from-the-mac). Only step 5 differs: you don’t choose folders or repositories. Runs work on those the project has, or in an empty folder if it has none. On Cloud, each repository starts from the branch chosen in the project. An older server doesn’t offer this.

- **Runs are in the project.** They get its notes and the connectors you chose for it. They can look up the project’s earlier runs on the same folder or repository. An answer may quote these, also in a channel.
- **Project conversation** opens the same conversation as in the app. It replies in the thread you last wrote to it in, including when work it gave out ends. Turn on **Send my DMs to the project conversation** to have every new DM go to it. You can still choose **New run** to start a run yourself.
- **Send as yourself** is a [sign-in](#use-slack-from-a-run-in-gratefulagents) of its own for each connection. Runs in the project, also those you start in the app, use the project’s and never the other one.

**Move a connection you already have** with **Use it for…** beside **Edit settings**. Its app, tokens and sign-in go along. Folders or repositories it works on join the project, unless they are in another one. Threads about other projects stop there. You can then connect another Slack for all other runs. In the same way a project’s Slack can go to another project or be used for all other runs again.

While the project is archived its Slack is paused, and messages sent meanwhile are not guaranteed to arrive. Disconnect or move it before you delete the project. A Slack [managed in the deployment](#alternative-manage-slack-in-the-deployment) is always the one for all other runs. Projects can still have their own beside it.

## Draft runs from personal DMs and mentions

If Alice DMs you “Can you check why login timed out?”, gratefulagents sends **you** a separate DM quoting Alice, with **Open original** and **What should I do about this message?** No run starts and no model sees the draft yet.

Reply **in the bot’s question thread** within 24 hours, for example “Find the cause and draft a reply. Don’t change code.” Only your instructions choose the work, repository and model. Alice’s message becomes quoted background in the saved run. The answer stays in that private thread, even if direct channel replies are on. Replying to Alice doesn’t start the draft. **Dismiss** it or leave it unanswered to do nothing.

### Turn it on

- **New Slack app:** In **Settings → Integrations → Connect Slack**, turn on **Draft runs from my DMs and @mentions** before **Create app in Slack**. Install as the person you’ll select as owner. The generated manifest includes the permissions below only when you opt in.
- **Existing app:** In **Edit settings → New runs**, turn on the same switch. Open the Slack app settings. In **Event Subscriptions → Subscribe to events on behalf of users**, add the events below, leaving the existing **bot events** in place. Check the **User Token Scopes** under **OAuth & Permissions**, then reinstall the app as the owner and save your settings in gratefulagents. No user token needs to be copied into gratefulagents for drafts.
- **Deployment-managed Cloud:** Enable `slack.draftRuns` and uncomment both the `user` and `user_events` blocks in the [manifest](../deploy/slack-manifest.yaml) before installing or updating the app as the owner.

| [Slack user event](https://docs.slack.dev/apis/events-api/) | User scope | What becomes a draft |
| --- | --- | --- |
| [`message.im`](https://docs.slack.dev/reference/events/message.im/) | `im:history` | Incoming one-to-one DMs from people |
| [`message.mpim`](https://docs.slack.dev/reference/events/message.mpim/) | `mpim:history` | Personal @mentions in group DMs |
| [`message.channels`](https://docs.slack.dev/reference/events/message.channels/) | `channels:history` | Personal @mentions in public channels |
| [`message.groups`](https://docs.slack.dev/reference/events/message.groups/) | `groups:history` | Personal @mentions in private channels |

**Access:** Slack sends all new messages visible to the authorizing member for the subscribed types, not just mentions. You can omit event/scope pairs you don’t want. The listener checks [the owner’s authorization](https://docs.slack.dev/reference/methods/apps.event.authorizations.list/) and filters unrelated messages before saving a draft. This is independent of the bot’s connected channels and doesn’t give anyone permission to start runs. Your own messages, bot posts, edits, Slack Connect and group-wide mentions like `@channel` don’t create drafts. DMs **to the bot** still work as usual.

Only the preview is kept as background (up to 2,900 characters; suspected credentials are hidden). No source attachments or surrounding conversation are fetched. Pending quotes are encrypted and cleared on use, dismissal, expiry or disabling drafts in Settings. The DM in Slack follows Slack’s retention rules. To stop Slack sending user events, also remove those subscriptions and unneeded scopes in Slack and reinstall. Slack may combine permissions you’ve granted the same app for other features.

## Use Slack from a run in gratefulagents

To let runs you start in the app or in Slack use Slack **as yourself**, go to the same destination in **Settings → Integrations → Slack**. For runs in a project with its own Slack, choose the project under **Use it for**. Under **Send as yourself**, choose **Sign in with Slack**. This is optional and separate from the bot and the `!search` command.

**Only you can use the bot with this sign-in.** Slack identifies you by your member ID in the connected workspace. Other people’s DMs, mentions, thread replies and clicks can’t start, steer, stop or approve work. On Cloud, signing in clears the teammate list. Signing out doesn’t restore it. Runs originally requested by teammates don’t get your sign-in, even if you resume them privately. Neither do subagents.

1. Choose **Open Slack app settings**. In **Agents**, enable **Slack Model Context Protocol (MCP) Server**. Use the same internal app, with non-rotating tokens. Your workspace may require admin approval.
2. In **OAuth & Permissions**, add `http://127.0.0.1` as a redirect URL (no port or path). Add these **user** token scopes: `search:read.users`, `im:write`, `chat:write`, `search:read.public` and `channels:history`.
3. Copy the **Client ID** and **Client Secret** from **Basic Information** into Settings, not a run. Choose **Continue to Slack** and approve as the owner of this connection. The Mac uses the secret once and doesn't save it. Only the resulting user token goes to the selected destination, stored with its Slack credentials. See [Slack’s setup guide](https://docs.slack.dev/ai/slack-mcp-server/connect-to-harnesses/) and [permission list](https://docs.slack.dev/ai/slack-mcp-server/).

Start a run in gratefulagents, DM the bot, use Slack Home or mention the bot in a connected channel. The same tools work with or without a repository. For example:

> Find Rahul from Payments on Slack and DM him asking when the migration will be ready.

The agent uses [Slack's official MCP server](https://docs.slack.dev/ai/slack-mcp-server/), not a bot DM. Messages come from you and replies go to you in Slack. If several people match, give the agent the intended person's Slack member ID. You can also ask:

> Search #incidents for recent messages about timeouts. Draft an update for #engineering, but don't post it yet.

The bot's channel list and draft settings don't restrict your personal account. The sign-in requests public channel history and search, not private channel or DM history. Slack can combine permissions you granted the same app earlier. Tool results and outgoing messages are visible to the model and saved in the run, unlike `!search` links.

The usual tool reviewer checks requests and asks you when needed. Chat and permission requests preview the recipient and formatted message. Workspace emoji that the app doesn't know stay as `:shortcodes:`. Check the destination and message before approving. Choose **Show arguments** in the app to see the exact request. If delivery is uncertain, check Slack before asking again.

The bot still delivers the run’s answer. In a channel, your usual draft or direct reply setting applies to that answer, not to messages you ask the agent to send as you. **Sign out of personal Slack** forgets your sign-in without disconnecting the bot. **Disconnect Slack** forgets both. Neither revokes access at Slack. Deployment-managed connections remain bot-only.

## Try a task in Slack

**Without a repository:** DM `Clone https://github.com/acme/api and explain how to run its tests.` Replace the example URL with your own. Reply in the same thread to keep working in that folder. The clone belongs to that run, not the Slack settings. It doesn't automatically load repository-specific setup or secrets, enable the built-in diff or track PRs. Ask for a diff in the thread if you need one. The usual permissions apply. Never paste a token into a prompt.

**With a default repository:**

1. In **Home**, choose **New run**, pick the repository and base branch, and enter a task: `Reproduce the sign-in timeout. Add a regression test and fix it. Don't push yet.`
2. Reply **in that thread**: `It only happens after the reset link expires.` The runner picks up the correction at the next opportunity. You can stop it without losing the run.
3. Open **Review changes**. Add a follow-up in the diff or reply in the thread. gratefulagents sends permission requests privately when the normal reviewer needs you.

## Alternative: manage Slack in the deployment

1. Configure the [cloud sign-in for the selected model](../PROVIDERS.md). For automatic checkout, verify a cloud run can check out the intended GitHub repository. Configure any GitHub token, repository environment and tools there. Use the narrowest GitHub permissions you need.
2. In [Slack app management](https://api.slack.com/apps), create an internal app **From a manifest** using [deploy/slack-manifest.yaml](../deploy/slack-manifest.yaml). Pick the owner's workspace. The manifest enables Agent view, Home, two shortcuts, events, interactivity and Socket Mode. No public callback, signing secret or global slash command is needed. If not using Slack Code, you can remove `features.code_channels` and the `code_channels:manage` bot scope before installing.
3. Under **Basic Information → App-Level Tokens**, generate an app token with **both** `connections:write` and `authorizations:read`. Under **OAuth & Permissions**, install the app and obtain the bot token. Reinstall after changing scopes. Use the same app for both tokens. Don't share its Socket Mode connection with another deployment.
4. Store the tokens through your secret manager in a Kubernetes Secret **in the server's release namespace**, not the runner namespace. Use the keys below. Don't put tokens in shell arguments, Helm values, Git, chat or a run.
5. Get the workspace ID (`T…`) and your Slack member ID (`U…` or `W…`, **Copy member ID** in your profile). Use IDs, not display names. Add the following to your existing [chart values](../deploy/chart/values.yaml), replacing the examples. Deploy the updated **server and runner** images and chart with your existing database and token key. The server applies the migrations on startup. Old runner images won't see the new background field.

```yaml
slack:
  existingSecret: gratefulagents-slack
  team: T0123456789
  owner: U0123456789
  repos: []  # Optional. For automatic checkout: [acme/api, acme/web]
  branch: main
  # Start DM-only. To add a channel, invite the app there and list its ID.
  channels: []
  # Optional, by channel: {C0123456789: acme/web}
  channelRepos: {}
  commanders: []
  directReplies: false
  draftRuns: false
  code: false
  idleMinutes: 720
```

6. Look for `Slack connected` in the server log, open **gratefulagents → Home**, then send `!help` in your DM. Try a read-only task before enabling channels. The server needs outbound HTTPS and secure WebSocket access to Slack, including `files.slack.com` for attachments.

### Credentials and settings

| Secret key | Server environment | Purpose |
| --- | --- | --- |
| `app-token` | `GRATEFUL_SLACK_APP_TOKEN` | `xapp-` · Socket Mode and verifying ambiguous event authorizations. |
| `bot-token` | `GRATEFUL_SLACK_BOT_TOKEN` | `xoxb-` · Messages, Home, session controls, bot-accessible history, files and reactions. |
| `user-token` (optional) | `GRATEFUL_SLACK_USER_TOKEN` | `xoxp-` · The configured owner's token, only for identity verification and `!search`. Omit the key entirely otherwise. |

The chart injects these into the **server only**. Without Helm, use the environment variables above and prefix each suffix below with `GRATEFUL_SLACK_`. Separate list entries with commas. Omit unused variables rather than setting them to empty strings. With no Slack variables the server uses the setup saved in Settings, if any. Incomplete deployment configuration prevents startup.

| Helm `slack.` field | Environment suffix | Meaning |
| --- | --- | --- |
| `team`, `owner` | `TEAM`, `OWNER` | Required workspace and owner IDs. Verify the owner carefully: this person can operate the installation. |
| `repos` | `REPOS` | Optional, up to 100 GitHub `owner/name` pairs. The first is the default checkout. Leave the list empty or omit the variable to start in an empty folder. |
| `branch` | `BRANCH` | Default base branch, `main` unless set. Must exist in the selected repo. |
| `model`, `effort` | `MODEL`, `EFFORT` | Defaults for new Slack runs. Omit to use the default ChatGPT model and its default effort. A `claude-` or `copilot/` model needs the corresponding shared sign-in on the server. |
| `channels` | `CHANNELS` | Internal channel IDs (`C…` or `G…`) where the app may work. Invite the bot as well. No Slack Connect or group DMs. |
| `channelRepos` | `CHANNEL_REPOS` | By channel, the repository to use there instead of the first, such as `C0123: acme/web`. As a variable, `C0123=acme/web,C0456=acme/api`. Both must be listed above. |
| `commanders` | `COMMANDERS` | Teammates who may **propose** work in those channels. Each task needs owner approval. |
| `idleMinutes` | `IDLE_MINUTES` | Thread reuse window, 1–525600 minutes. Default 720 (12 hours). Independent of runner idle time and disk retention. |
| `directReplies` | `DIRECT_REPLIES` | `false` by default. `true` sends progress and final answers straight to ordinary connected channels. |
| `draftRuns` | `DRAFT_RUNS` | `false` by default. With [user events](#draft-runs-from-personal-dms-and-mentions), ask privately about DMs and personal mentions. |
| `code` | `CODE` | `false` by default. `true` lets the owner create Slack Code channels. |

## In Slack

**Start or continue.** By default, a new top-level DM or `@gratefulagents` mention in a connected channel starts a run. Mention the app inside an existing thread to start there. Reply in that thread without mentioning it again. After the idle window, a fresh DM request or a new mention starts another run; a running or waiting run stays connected. Each thread has one current workspace. Use a separate thread for parallel work.

**Home.** The owner sees up to ten Slack runs, active ones first, with thread links, status, a draft count and any attached repository, branch and PRs. Use **Steer** or **Resume** to send instructions, **Review changes** to see the diff, or **Stop** to interrupt. Resuming a run displaced by a newer one opens a fresh private thread. Check the destination shown on follow-up forms for channel runs.

**Message shortcut.** **Work on this privately** on a message in an allowed channel opens a task form with the message in a separate, editable background field. Check both fields before submitting. The new run goes to your DM, not the original channel.

| Send | What happens |
| --- | --- |
| `!help` | Show a short guide. |
| `!status` | Get the current state. The owner also gets run details, PRs, pending approvals and drafts privately. |
| `!changes` | Get a private **Review changes** button. The modal shows totals and previews up to 8 files and 24 lines per file. If the runner has gone away, resume and retry. |
| `!stop` or Slack's **Stop** | Interrupt the current run. Send another message when ready to continue. |
| `!new repo=acme/web branch=release/v2 model=opus Fix the redirect` | Start fresh without importing earlier thread text. Stop a busy run first. The [options](#options-in-a-message) work only on new runs. |
| `!aside …` or `(aside) …` | Leave a note for people. gratefulagents ignores it, including on later history reads. |
| `!project What needs my attention?` | Owner DM only, in [a project’s own Slack](#give-a-project-its-own-slack). Talk to the project’s conversation, which knows its runs and can start more. Reply in the thread to go on. |
| `!models` | Owner DM only. Refresh the models and reasoning levels available at this destination without starting a run. |
| `!runs` → `!link RUN_ID` | Owner DM only. Find recent runs and link an unlinked one in a new DM thread. Only runs in configured repositories can be linked. On Mac, they must be separate worktrees, never your original checkout. Runs without a repository appear only if they started through this Slack connection. No replay of old answers. Future turns, including ones started from the desktop, can post to the linked destination. |
| `!read #incidents What changed just before the timeout?` | Owner DM only. Choose a Slack channel mention or paste its ID. Include excerpts from up to 15 recent messages in an allowed channel as background **in the saved run**. Omit the question for a summary. |
| `!search timeout after:2026-12-01` | Optional, owner DM only. Return up to 15 ephemeral links to matching public messages, newest first. Does not send the results to the model or create a run. |
| `!code repo=acme/api Fix the timeout` | Optional, owner DM only. Start a dedicated private Slack Code channel. Use `!archive` there when idle. |

### Options in a message

Add these to the message that starts a run, in any order. Inside backticks they are part of your task.

| Option | What it does |
| --- | --- |
| `repo=acme/web` | Pick a configured repository instead of the channel's repository or the default. A bare name works when only one repository has it. To clone a different project, ask in the task instead. |
| `branch=release/v2` | Start from this branch of a configured repository. |
| `model=opus` | Use this model. Give its whole ID, or a part between dashes such as `opus`. For an unknown name you get a list to choose from, but a whole ID that starts with `gpt-`, `claude-` or `copilot/` is always tried. You need to be signed in to its provider at that destination. The reasoning effort in the settings is for the model in the settings, so it isn't used here. Only the owner can choose a model. |
| `effort=high` | Owner only. Set reasoning effort for this run, with or without `model=`. Use a level shown by `!models`, or `effort=default` to use the model’s own level. |

### What gets shared

- **Errors:** The bot sends command errors and run failures as new messages in the owner’s DM, never in the original thread or to a teammate. This also applies with direct replies turned on and in Slack Code channels. Open **Home** to resume the run.
- **DMs:** gratefulagents edits one progress message as it works. It sends only the finished top-level answer through Slack's streaming API, not speculative tokens, reasoning or raw tool output. Long answers are split. Unsupported streaming falls back to ordinary messages. The owner can rate the result with the feedback buttons.
- **Ordinary channels:** Replies are held by default, even in private channels. The owner gets a DM with the destination, thread link, full preview and **Post reply**, **Edit** or **Dismiss**. Editing a draft longer than 3,000 characters requires writing a replacement. Held replies don't show a public progress card. With `directReplies: true`, **everyone in the channel can see the answer**. Progress in channels shows tool categories, not command details. The server checks channel sharing again before posting.
- **Teammates (Cloud without personal Slack only):** Only a listed requester can propose work in an allowed channel, and only that requester or the owner can follow up on that thread. The owner must choose **Allow once** on the exact text and checkout for **each** request, including corrections. Proposals expire after 24 hours. They are plain text only, at most 3,000 UTF-8 bytes, with no attachments or added history. Requesters can see basic status and stop their own run. Home, private controls and tool permissions belong to the owner.
- **Tool permissions:** These are separate from accepting a task or publishing an answer. **Allow once** and **Deny** refer to the exact pending question. If the action can't be displayed safely in full or requires private values, only denial is available in Slack. Use gratefulagents to review it. Never send credentials in Slack, including in files or screenshots. Credential detection is a precaution, not a guarantee.
- **Run access:** The repository list limits checkout selection and which runs can be linked. It does **not** restrict everything a GitHub token or configured tool can read. Approved work runs as the owner with their normal tools, environment and reviewer. In a project’s own Slack the agent also gets the project’s notes and can look up its earlier runs on the same folder or repository, including ones that were never in Slack, and an answer may quote them. In the Slack for all other runs it can’t. Only approve instructions you would issue yourself.
- **Context:** For the owner's thread requests, gratefulagents can quote up to 40 accessible earlier messages (16,000 bytes, at most three pages), then newer replies on later turns. It stores quotes and file excerpts separately from your instructions. The agent sees them as untrusted background; the permission reviewer doesn't receive them as your words. Channel context supplied by the Agent view does not automatically read the channel. Up to four images of 5 MiB each and three UTF-8 files of 256 KiB each are supported; at most 64 KiB per text file goes inline. File downloads require Slack's private file host and don't follow redirects. Inaccessible or oversized material can be skipped. Accepted tasks and their included context become normal run data.

### Optional search, Code and PR updates

**Search:** To enable [Slack Real-time Search](https://docs.slack.dev/apis/web-api/real-time-search-api/), uncomment the manifest's user `search:read.public` scope, have the owner authorize the app, and supply their `user-token`. Search is workspace-wide for accessible public messages, not restricted to connected channels. It returns source links only. To start a run, open the original message in a connected channel and use **Work on this privately**, or explicitly use `!read`.

**Slack Code:** Requires the manifest's Code feature and scope, workspace support and `slack.code: true`. The channel is one session and doesn't roll over with the idle timer. Use `/run-tests`, `/create-pr` or `/summarize` there. They submit instructions directly to the run. **All channel members see replies and source diffs without the ordinary draft review step.** Be careful whom you invite. The app checks that the channel is private, active, unshared and marked as an agent channel. The Code tab shows a complete unified patch or is cleared for empty, binary, incomplete, suspect or oversized patches (over 1,000,000 bytes). Slack's PR tab needs the Slack Code GitHub App to have repository access; the regular PR link and the gratefulagents GitHub token don't depend on that app.

**PR updates:** Include an exact `https://github.com/owner/repo/pull/123` link in the agent's finished answer. On Mac the selected folder must have a single matching GitHub `origin` and notifications need a GitHub token saved on this Mac. gratefulagents tracks up to five matching PRs per run for 14 days. It checks up to eight per minute with the existing GitHub token and privately notifies the owner of draft/open/closed/merged changes and completed checks. It checks both check runs and commit statuses for the same head SHA. Incomplete data is not treated as success. Forks get lifecycle updates only. No GitHub webhook or workflow is installed.

## Operations and checks

- An accepted request outlasts a network failure or a rate limit: it is tried again every 15 seconds until Slack answers.
- When a run on the Mac moves to the cloud, its thread says so once. To go on in Slack, send `!runs` to the cloud's app and link it.
- On Mac the background process holds the local service lock and uses SQLite. In Cloud one server replica holds a Postgres advisory lock; keep its `GRATEFUL_TOKEN_KEY` stable. Accepted work is queued encrypted and processed in order per conversation. Consumed payloads are cleared; duplicate receipts expire after seven days. A restart resumes pending work and delivery checkpoints. Slack sends and database commits are not atomic: a network interruption can still repeat a message or leave a multi-part draft partially sent. Check the thread before reposting.
- If nothing arrives, choose **Check connection**, which says what Slack refused. Check `Slack connected`, the team and owner IDs, both app-level scopes, the bot installation, and any optional user token. If only DMs work, check membership, channel ID, external sharing and event subscriptions. Reapply the manifest if Home, shortcuts or native Stop are missing. For deployment-managed apps, rotate tokens via the Secret and restart the server pods. Clear `slack.existingSecret` and roll out again to return control to the desktop.
- For a live smoke test, use a test repository. Verify a DM, a mid-run correction, **Stop** and **Resume**, a diff and a test request. Then try an internal test channel: confirm a bystander's reply doesn't steer, a teammate proposal needs consent, and a dismissed draft never posts. Verify optional features separately before inviting collaborators.
- For automated checks, `cargo test --locked -p service --lib slack::` exercises the Mac listener and `cargo test --locked -p slack-kit` checks the shared protocol. Run `dev/postgres cargo test --locked -p server` for the server suite on a disposable Postgres instance, or append `--lib slack::` to select just the Slack tests. They use fake Slack, GitHub and runner responses. Ordinary `cargo test --workspace` skips Postgres tests without `TEST_DATABASE_URL`. `make charts` checks the Helm chart.
- On a graphical Mac, `cargo test --locked -p desktop --features driver --test dogfood settings -- --ignored --exact --nocapture` exercises the Settings window against a temporary cloud server with fake credentials. It prints the screenshot directory.
