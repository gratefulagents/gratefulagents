# ChatGPT and Claude in gratefulagents

Open **Settings → Accounts** in the sidebar or press **⌘,** to sign in to either account or both. Each row shows where the sign-in works, an email or shortened account ID when available, and the usage windows and reset times the provider reports. **Refresh** checks both subscriptions without sending a prompt. Sign-out asks for confirmation and names the places it affects. A shared server sign-in appears once.

**Claude Code:** Choose **Sign in**, approve access in your browser, then paste the complete `code#state` into the masked field and choose **Complete sign-in**. In a terminal, run `runner login claude`, open the link and paste the code at the hidden prompt. Both accept the full callback URL instead if it includes `code` and `state`. The app reads the URL without opening it. Finish within ten minutes. No Claude executable or API key is needed.

Existing Claude OAuth sign-ins keep working. If an earlier version signed you in through an installed Claude Code app, sign in once again in gratefulagents. It does not read, change or sign out of the old profile or your terminal account.

**ChatGPT:** Choose **Sign in** or **Use a device code**. In a terminal, run `runner login chatgpt` or `runner login chatgpt --device-code`.

Choose a model in the app or with `runner run --model <id> "task"`. `runner logout chatgpt` and `runner logout claude` each affect only the named provider.

The saved model selects the provider: `claude-` IDs use Claude Code; existing ChatGPT model IDs keep working. If only one account is available, a **new** run with no explicit model can use it. A saved run or explicit model never silently switches subscriptions. Changing the model explicitly sends the next turn, including the portable conversation history, to the selected provider.

## Inspect the prompt

```sh
runner debug prompt --dir .
runner debug prompt --model claude-sonnet-4-6 --json
runner debug prompt --subagent --json
```

This previews the first request in a local folder. It reads the saved defaults, command rules, standing instructions, project `AGENTS.md` and skill listings. It doesn't open the run database, sign in, start MCP servers, execute a command in the project or call a model. The summary measures sections before redaction. The token count is a rough estimate (four bytes per token), not provider usage. `--json` includes the redacted Responses or Messages body, including tool definitions. Paths, rules, skill listings and editable instructions are replaced with labels. Model IDs and effort settings are visible. No live model catalogue, MCP tools or conversation are included.

[Prompt assembly](crates/runner-core/src/prompts.rs) combines [built-in templates](crates/runner-core/src/prompts) and environment policy into the system prompt. Editable instructions and skill metadata come before the conversation as labeled user context, rebuilt on each request and not saved as a user's message. The reviewer receives its own policy and structured input. Only the main agent can delegate; it works alone by default and gets the management tools once a child exists. Consecutive built-in file and image reads can overlap in groups of four. Results stay in call order and no group crosses a different tool or permission request.

## Provider requests

Local runs and cloud pods use the same provider clients. [Claude OAuth](crates/runner-core/src/claude.rs) checks the returned state and exchanges the code with PKCE. The [Messages client](crates/runner-core/src/claude/messages.rs) sends the selected model ID and an access token directly. If an account or model requires the official app, the request can be refused. There is no fallback to a different subscription or a separately billed API.

| Feature | ChatGPT | Claude Code |
| --- | --- | --- |
| Sign-in | Rig's ChatGPT OAuth browser flow or `--device-code`; exchange at `/oauth/token`. | Browser approval and a pasted `code#state` or callback URL; exchange at `/v1/oauth/token`. |
| Refresh and sign-out | Rig refreshes the stored grant. Sign-out attempts revocation and forgets it. | One refresh at a time. A rejected access token gets one refresh and retry. Sign-out forgets the grant. |
| Models and effort menu | `GET /backend-api/codex/models?client_version=…` supplies visible models, supported effort levels, defaults and image support. | `GET /v1/models` lists models and capabilities. Built-in choices remain available when discovery fails. |
| Streaming replies | `POST /backend-api/codex/responses` with `input`. Reads Responses events. | `POST /v1/messages?beta=true` with `system`, `messages` and `tools`. Reads Messages deltas and resumes `pause_turn` replies. |
| Reasoning | `reasoning.summary: auto` and optional `reasoning.effort`; replays encrypted reasoning on compatible turns. | Adaptive `thinking` with `output_config.effort`, or `thinking.budget_tokens` for budget-based models. |
| Tools, plans, MCP and subagents | Function definitions use `parameters`; calls and results use `function_call` and `function_call_output`. | Function definitions use `input_schema`; calls and results use `tool_use` and `tool_result`. |
| Approval review | Strict JSON schema in `text.format`. | The same schema in `output_config.format`. Both accept `allow`, `deny` or `ask`. A failed review cannot approve a command. |
| Images | `input_image` with image data. | `image` blocks with a base64 source. Both describe missing images in text and retry without images if rejected. |
| Web search | `web_search` is an ordinary gratefulagents function. No hosted search tool. | The same `web_search` function, run by gratefulagents. |
| Session and prompt cache | `prompt_cache_key` and `session-id`. | `x-claude-code-session-id` uses the run or subagent ID. Rig sets prompt cache points. |
| Long conversations | `context_management` requests compaction at 240,000 input tokens. | On supported models, `compact_20260112` starts at 400,000 input tokens for windows of 1M or more, or 150,000 for smaller or unknown windows. |
| Plan usage and retries | `GET /backend-api/wham/usage` reads primary and secondary windows. Plan-limit errors stop the turn. | `GET /api/oauth/usage` reads the five-hour and seven-day windows. A rejected subscription stops the turn; temporary throttles follow the provider’s retry advice. |

Claude agent replies use the `max_tokens` limit from `/v1/models`, then Rig’s built-in model catalog if the limit is missing. Reviews and models with no known limit use 16,384 tokens. This is separate from the conversation gauge. If a reply ends mid-edit, the incomplete call does not run and the agent is asked to use smaller patches.

The [shared model loop](crates/runner-core/src/model.rs) handles streaming, cancellation, retry and display links. [ChatGPT](crates/runner-core/src/chatgpt.rs) and [Messages](crates/runner-core/src/claude/messages.rs) supply the wire formats. [History replay](crates/runner-core/src/event.rs) uses a compacted turn only if its API, provider and model match. Otherwise it reconstructs the conversation from saved text, images and tool calls/results, not private reasoning, opaque search data or display-only source footers.

## gratefulagents APIs used by both

- **Web search:** On the Mac and in pods, [the gratefulagents search tool](crates/runner-core/src/tools/web.rs) sends the approved query to DuckDuckGo. Only if DuckDuckGo blocks it does gratefulagents send the same query to [Mwmbl](https://mwmbl.org/). Neither search needs an API key or the model's credentials. The reviewer checks each new query. The run shows the query, up to eight titles, links and snippets, and whether Mwmbl answered. gratefulagents doesn't follow redirects, open result pages or fall back to a model provider.
- **Work and permissions:** The same agent runs file edits, shell commands, background processes, plans, MCP, setup, skills, Git and subagent controls. Both use the same sandbox, reviewer policy and user prompts. Subagents can choose models and effort from the run's subscription. To resume a saved child after switching providers, switch the run back to that child's provider.
- **Runs:** Local runs use the service and SQLite. Cloud runs use `/v1/runs` and `/v1/runs/{run}` with the same `messages`, `watch`, `images`, `answer`, `cancel`, `read-now`, `work` and `subagents` routes. Moving a run changes where it works, not which account it uses.
- **Cloud sign-in:** ChatGPT keeps `/v1/login`, `/v1/login/token` and `/v1/limits`. Claude uses `/v1/claude/login`, `/v1/claude/login/token` and `/v1/claude/limits`. The server owns refresh after handover. A pod can get only the access token for its active turn via `/v1/runner/runs/{run}/token` or `/v1/runner/runs/{run}/claude-token`. Claude can POST a rejected-token fingerprint to request a refresh.
- **Upgrade:** Deploy the matching server and runner with [migration 0038](crates/server/migrations/0038_provider_logins.sql) before using Claude in the cloud. The original ChatGPT logins remain in place. The client checks for Claude support before sending a Claude run to an older server.

See the [scripted runs](crates/service/tests/runs.rs), [sign-in tests](crates/runner-core/tests/claude.rs), [pod tests](crates/runner/tests/pod.rs) and [shared server contract](crates/api/src/contract.rs) for executable examples.
