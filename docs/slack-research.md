# Slack in coding agents

December 17, 2026, with Cursor and setup added on December 22. Based on the vendors’ documentation and release notes, not hands-on tests. Some features are previews or plan-specific.

**Who can see a run and who can steer it are separate decisions.** Codex restricts follow-ups to the requester, Claude invites the team, and Copilot offers a choice. A public progress update need not grant control of someone else’s agent.

## Cursor, feature by feature

[Cursor’s Slack page](https://cursor.com/docs/integrations/slack) now describes the app as **Build (fka Cursor)**, mentioned as `@Build`. It runs in Cursor’s cloud, on a pool or on a named machine.

| | Cursor | gratefulagents |
| --- | --- | --- |
| Setup | One hosted app: **Connect**, allow it, pick a default repository, turn on usage-based pricing. | Your own app: a filled-in link, two tokens, your name, a repository. Slack connects straight to your Mac or server. |
| Choosing a repository | From the message, recent activity, keyword routing rules, a default for the channel, then a general default. | Choose in the Slack shortcut or **New run** form, or use `repo=` in the first message. Otherwise the channel's default, then a general default. |
| Options in a message | `repo`, `env`, `branch`, `model`, `autopr`, `worker`, `pool`, `channel`. Repository, environment, branch and model also in plain words. | `repo=`, `branch=` and `model=`. |
| Following up | Plain replies steer by default. An admin can require mentions. Each sender’s own access and billing apply to their turn. | Plain replies steer, from the requester and the owner. Everything runs as the owner, who approves each request of a teammate. |
| Progress | A short plan first, then one status line, then **View PR** and **Open in Grok Build**. | One card with the steps, then the answer with **Review changes** for repository runs in DMs. Reply in the thread to continue. No link that opens the run in the app. |
| Reviewing | On GitHub or in the browser. Summaries can include pictures of the diff. | The diff opens in Slack. Answers for a channel wait for the owner. |
| Managing runs | `list my agents`, and a menu on each message to follow up, switch repository or delete. | Home shows ten runs with their controls. `!runs` and `!link` bring in runs started in the app. |
| Starting without a mention | [Automations](https://cursor.com/docs/cloud-agent/automations): on a schedule, a new message, an emoji or a new channel. | None. |

Worth taking next, in this order: a link from the thread to the run in the app, and pictures sent back to Slack.

## From request to result

| Agent | Slack → agent | Agent → Slack and user controls |
| --- | --- | --- |
| [OpenAI Codex Cloud](https://developers.openai.com/codex/integrations/slack/) | Ask `@ChatGPT` to use Codex Cloud. It reads the thread and infers a repository or asks which one. Only the requester can steer the task by mentioning it again. | Posts a task link and completion summary in-thread. With no environment, the requester can choose a repository or cancel. Private channels and DMs can require confirmation before sharing context. |
| [Claude Code → Claude Tag](https://code.claude.com/docs/en/slack) | Since August 3, 2026, the former research preview is part of Claude Tag (Team and Enterprise). `@Claude` starts a [shared session](https://claude.com/docs/claude-tag/overview); others can redirect it with ordinary replies. | A [live checklist](https://claude.com/docs/claude-tag/users/use-cases/fix-bugs) shows progress. **View session** reveals details; Claude reports a tested fix or a diagnosis and can link a draft PR back to the thread. |
| [GitHub Copilot](https://docs.github.com/en/copilot/how-tos/use-copilot-agents/cloud-agent/integrate-cloud-agent/slack) | `@GitHub` can answer a question first, then act via **Create a pull request**. By default, only the initiator can direct the session; **Allow all users** opens it to others with repository write access. | Shows progress, a live log link, **Cancel**, and a PR card with a file summary. Follow-ups can revise the PR in the same thread. |
| [Devin](https://docs.devin.ai/integrations/slack) | `@Devin` starts a session. `!ask` requests a read-only answer; `!aside` excludes a reply from context. Teams can require mentions or restrict control to the requester. | Posts updates and PRs; **Follow thread** opts into completion alerts. Even a session started outside Slack can [request a person’s input by DM](https://docs.devin.ai/work-with-devin/devin-across-your-tools/slack). |

## Other useful interaction patterns

| Agent | What makes the return trip useful |
| --- | --- |
| [Factory Droid](https://docs.factory.com/delegations/slack) | A mention starts work. One progress message updates in place. Reply to a question, then approve, reject or revise a proposed plan. Use **Open in web** for the full transcript. |
| [OpenHands](https://docs.openhands.dev/openhands/usage/cloud/slack-installation) | Send an existing message via its context menu, then choose a repository or none. **Eyes**, **check** and **x** reactions distinguish accepted, completed and failed requests. |
| [Kiro](https://kiro.dev/docs/integrations/slack/) | A mention or assigned list item starts work. Emoji on the task summary approve or reject a plan. Only authorized users can decide; matching reactions elsewhere have no effect. |
| [Amp](https://ampcode.com/docs/integrations/slack) | The thread starter can approve one tool call or grant thread-scoped access. A collaborator without access can ask the starter for control rather than silently taking over. |
| [OpenCode](https://opencode.ai/console/integrations/slack) | A mention, DM or message shortcut starts work. A web session can also post to Slack; **Link session to thread** makes that thread a two-way continuation. |

## What gratefulagents takes from engg-operator

Reviewed the sibling project's `user-docs/docs/integrations/slack.md`, `platform-app/frontend/src/lib/slackManifest.ts`, `cmd/agent/slack_*` and `internal/slack/`. The [implementation guide](slack.md) describes the behavior here, not a second copy of the operator's installation model.

| Decision | Why |
| --- | --- |
| Keep one run per thread. Mention once in a channel, then reply normally. Use `!aside` for people-only replies, `!new` for a clean start. | Matches engg-operator's steering and 12-hour default. A correction during a long test should reach the agent, not launch another checkout. |
| Keep explicit checkout selection, bounded thread quotes, screenshots, small text files, a single edited progress card and native Stop. | A report, its evidence, and the resulting work stay together. Code and tool details do not belong in a shared progress message. |
| Separate permission to **start work**, permission to **run a tool**, and permission to **publish a reply**. | gratefulagents uses one person's cloud installation, not separate project credentials. A teammate can propose a task but cannot spend the owner's access without a private, single-use decision. A reply draft alone would be too late. |
| Use Home as the owner's dashboard. Add message shortcuts and private diff review. | Borrow the context-menu entry from OpenHands, the in-place checklist from Claude and Factory, and the review loop from Copilot. No need to set up a public callback or a second web console. |
| Let the owner link a cloud run to a new DM, and monitor PRs and checks privately. | Like OpenCode's two-way handoff, the thread and desktop drive the same run. Linking doesn't replay old output into Slack. |
| Use an internal app on the server, not one connector per project or pod. | The server already owns the run state and can deliver approvals and GitHub notifications after the runner exits. One Socket Mode reader per database prevents replicas competing for events. |

## Slack API decisions · December 17, 2026

- **Setup.** A [link with the manifest in it](https://docs.slack.dev/app-manifests/) opens Slack’s page for a new app with everything filled in. Slack has no such link for the app-level token, so the checklist says where to find it. [users.list](https://docs.slack.dev/reference/methods/users.list/) needs only the `users:read` scope the app already has, and saves the owner from looking up a member ID.
- **Entry and identity.** Use [Agent view](https://docs.slack.dev/ai/developing-agents/) and [App Home](https://docs.slack.dev/surfaces/app-home/) together in the [manifest](https://docs.slack.dev/reference/app-manifest/). [Socket Mode](https://docs.slack.dev/apis/events-api/using-socket-mode/) handles events, forms and actions. Check the bot's app against the socket and resolve ambiguous [event authorizations](https://docs.slack.dev/reference/methods/apps.event.authorizations.list/) rather than assuming Slack listed every installation.
- **Progress and control.** [Session status](https://docs.slack.dev/reference/methods/agents.sessions.setStatus/) and the [stop event](https://docs.slack.dev/reference/events/agent_session_stopped/) keep the native Stop control connected to the actual runner. The [plan block](https://docs.slack.dev/reference/block-kit/blocks/plan-block/) shows work in progress. Only a saved final answer goes into a [stream](https://docs.slack.dev/reference/methods/chat.startStream/); split at 12,000 characters per stream, then [finish](https://docs.slack.dev/reference/methods/chat.stopStream/) with [feedback](https://docs.slack.dev/reference/block-kit/block-elements/feedback-buttons-element/).
- **Navigation and forms.** Use [message mentions](https://docs.slack.dev/reference/block-kit/block-elements/message-mention-element/) for thread links. Following the December 16 [changelog](https://docs.slack.dev/changelog/), set `show_search_input` explicitly on the repository menu rather than depending on the January 2027 default. Send GET parameters in the query, not a request body.
- **Context.** Use [thread history](https://docs.slack.dev/reference/methods/conversations.replies/) for ordinary conversation context. [Real-time Search](https://docs.slack.dev/apis/web-api/real-time-search-api/) has separate access and retention rules. Use [assistant.search.context](https://docs.slack.dev/reference/methods/assistant.search.context/) for an explicit public-message search, return ephemeral source links, and never save its results as run history.
- **Code review.** [Slack Code](https://docs.slack.dev/ai/slack-code/) is opt-in. Verify [channel properties](https://docs.slack.dev/ai/slack-code/code-channel-properties/) before sending a patch. Register [commands per channel](https://docs.slack.dev/ai/slack-code/agent-slash-commands/) at runtime and use [diff and PR tabs](https://docs.slack.dev/reference/methods/agents.conversations.setView/) where available. Ordinary threads and Home don't require Slack Code.
