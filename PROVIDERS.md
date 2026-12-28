# ChatGPT and Claude in gratefulagents

Open **Settings → Accounts** in the sidebar or press **⌘,** to sign in to either account or both. Each row shows where the sign-in works, an email or shortened account ID when available, and the usage windows and reset times the provider reports. ChatGPT's row also shows its credits, a monthly cap and the limits of single models, if the plan has them. **Refresh** checks both subscriptions without sending a prompt. Sign-out asks for confirmation and names the places it affects. A shared server sign-in appears once.

**Claude Code:** Choose **Sign in**, approve access in your browser, then paste the complete `code#state` into the masked field and choose **Complete sign-in**. In a terminal, run `runner login claude`, open the link and paste the code at the hidden prompt. Both accept the full callback URL instead if it includes `code` and `state`. The app reads the URL without opening it. Finish within ten minutes. No Claude executable or API key is needed.

Existing Claude OAuth sign-ins keep working. If an earlier version signed you in through an installed Claude Code app, sign in once again in gratefulagents. It does not read, change or sign out of the old profile or your terminal account.

**ChatGPT:** Choose **Sign in** or **Use a device code**. In a terminal, run `runner login chatgpt` or `runner login chatgpt --device-code`.

Choose a model in the app or with `runner run --model <id> "task"`. `runner logout chatgpt` and `runner logout claude` each affect only the named provider.

The saved model selects the provider: `claude-` IDs use Claude Code; existing ChatGPT model IDs keep working. If only one account is available, a **new** run with no explicit model can use it. A saved run or explicit model never silently switches subscriptions. Changing the model explicitly sends the next turn, including the portable conversation history, to the selected provider.

## Credentials on this Mac

The app keeps local sign-ins, the cloud install token, any local GitHub token and [Slack credentials](docs/slack.md) in separate files in `~/Library/Application Support/grateful-next` (or `GRATEFUL_HOME`). It creates these files with owner-only permissions (`0600`) and replaces them atomically. The files are not encrypted by the app. Other programs running as you may be able to read them. Keep this folder outside your projects and don't share it or its backups.

**Upgrading from Keychain:** The app doesn't read or delete old Keychain entries. In **Settings → Cloud**, enter the install token again to reconnect a server, or add your local GitHub token again if you use one without a server. Server-side credentials and the ChatGPT and Claude sign-ins already saved in files are unchanged. If your server keeps the ChatGPT sign-in, this Mac can use it without the server only until the last access token it got runs out. Then reconnect the server, or sign in to ChatGPT again in **Settings → Accounts**.

## Check a failed request

For a run on this Mac, look in `~/Library/Application Support/grateful-next/providers.log` (or `$GRATEFUL_HOME/providers.log`). The first failed model request creates the file for your account only. Each line is one failed attempt, including retries, reviews and web tool calls. Match the time and run ID to the run. You can delete the file without affecting your runs.

The log includes the provider, HTTP status when available, and recognized model, request ID, error codes and fields. For a Claude Code version error, it also records the client version sent and the version required when given. It doesn't copy prompts, credentials, raw response bodies or arbitrary error messages. The log stays on this Mac and isn't part of the conversation.

A run that stops on a failed ChatGPT request shows the HTTP status, and what ChatGPT said if that is one short line. It never shows a whole error page.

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
| Refresh and sign-out | One refresh at a time, five minutes early. A rejected access token gets one refresh and retry. A refused refresh ends the sign-in. Sign-out forgets the grant, then attempts revocation. | One refresh at a time. A rejected access token gets one refresh and retry. Sign-out forgets the grant. |
| Models and effort menu | `GET /backend-api/codex/models?client_version=…` supplies visible models, supported effort levels, defaults and image support. `persistent` is left out: it is how Codex keeps working for hours, not an effort level. | `GET /v1/models` lists models and capabilities. Built-in choices remain available when discovery fails. |
| Streaming replies | `POST /backend-api/codex/responses` with `input`. Reads Responses events. | `POST /v1/messages?beta=true` with `system`, `messages` and `tools`. Reads Messages deltas and resumes `pause_turn` replies. |
| Reasoning | `reasoning.summary: auto` and optional `reasoning.effort`; replays encrypted reasoning on compatible turns. The API refuses `ultra`, so the model's hardest other level is sent for it. | Adaptive `thinking` with `output_config.effort`, or `thinking.budget_tokens` for budget-based models. |
| Tools, plans, MCP and subagents | Function definitions use `parameters`; calls and results use `function_call` and `function_call_output`. | Function definitions use `input_schema`; calls and results use `tool_use` and `tool_result`. |
| Approval review | Strict JSON schema in `text.format`. | The same schema in `output_config.format`. Both accept `allow`, `deny` or `ask`. A failed review cannot approve a command. |
| Images | `input_image` with image data. | `image` blocks with a base64 source. Both describe missing images in text and retry without images if rejected. |
| Web search and pages | Reviewed `web_search` and `web_open` functions use Codex's `alpha/search`, then a separate Responses request with `web_search` if needed. | The same functions use a separate Messages request with `web_search` or `web_fetch`. |
| Session and prompt cache | `prompt_cache_key` and `session-id`. | `x-claude-code-session-id` uses the run or subagent ID. Rig sets prompt cache points. |
| Long conversations | `context_management` requests compaction at 240,000 input tokens. | On supported models, `compact_20260112` starts at 400,000 input tokens for windows of 1M or more, or 150,000 for smaller or unknown windows. |
| Plan usage and retries | `GET /backend-api/wham/usage` reads primary and secondary windows, limits of single models, credits and monthly caps. While credits are left, a full window is not a reached limit. Plan-limit errors stop the turn. | `GET /api/oauth/usage` reads the five-hour and seven-day windows. A rejected subscription stops the turn; temporary throttles follow the provider’s retry advice. |

Claude agent replies use the `max_tokens` limit from `/v1/models`, then Rig’s built-in model catalog if the limit is missing. Reviews and models with no known limit use 16,384 tokens. This is separate from the conversation gauge. If a reply ends mid-edit, the incomplete call does not run and the agent is asked to use smaller patches.

The [shared model loop](crates/runner-core/src/model.rs) handles streaming, cancellation, retry and display links. [ChatGPT](crates/runner-core/src/chatgpt.rs) and [Messages](crates/runner-core/src/claude/messages.rs) supply the wire formats. [History replay](crates/runner-core/src/event.rs) uses a compacted turn only if its API, provider and model match. Otherwise it reconstructs the conversation from saved text, images and tool calls/results, not private reasoning, opaque search data or display-only source footers.

## gratefulagents APIs used by both

- **Web search and pages:** On the Mac and in pods, the reviewer checks each new query, or the full URL and optional text to find, before [the web tools](crates/runner-core/src/tools/web.rs) send it to the run's provider. Lookups use your plan. Neither the agent nor the reviewer gets a hosted search tool. A lookup has no conversation history, other tools or project instructions. The runner never connects to result sites itself.
- **Results:** ChatGPT first tries [Codex's experimental search endpoint](https://github.com/openai/codex/blob/main/codex-rs/codex-api/src/search.rs) for readable text without a second model reply. If unavailable it asks the same model to use [OpenAI web search](https://developers.openai.com/api/docs/guides/tools-web-search/). [Claude search](https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-search-tool) returns encrypted hits, so the agent gets the links and Claude's cited summary. [Claude web fetch](https://platform.claude.com/docs/en/agents-and-tools/tool-use/web-fetch-tool) can return page text. Hosted tools can rephrase a query. The readable results are ordinary tool outputs, so they survive a provider switch. Failures go back to the agent, never to another subscription or search engine.
- **Work and permissions:** The same agent runs file edits, shell commands, background processes, plans, MCP, setup, skills, Git and subagent controls. Both use the same sandbox, reviewer policy and user prompts. Subagents can choose models and effort from the run's subscription. To resume a saved child after switching providers, switch the run back to that child's provider.
- **Monitors:** Ask the agent to watch for a change while it works, for example “Watch the server log for errors while you run the tests.” `monitor` starts a shell command under the same rules as `shell`. Each flushed stdout line can wake the agent, even after it finishes a turn. The runner batches nearby lines, waits at least five seconds between batches and shortens long output. A quiet monitor makes no model requests. The last partial line and stderr arrive on exit. Stop it like any background command, or with `write_stdin` and `stop: true`. It ends after five minutes by default (`timeout_ms`, up to 30 minutes), or sooner if the local background process or cloud pod exits. Moving a run doesn't restart monitors.
- **Earlier runs:** The agent can [search and read](crates/runner-core/src/past.rs) what was said, done and printed in the project's other runs: on the Mac those of the same folder, in the cloud those on the same repository, which the server looks in (`/v1/runner/runs/{run}/look-back`). It finds what either provider condensed of its own conversation the same way, as the saved events keep all of it. What it finds goes to its own run's provider, even if the earlier run used the other one.
- **Runs:** Local runs use the service and SQLite. Cloud runs use `/v1/runs` and `/v1/runs/{run}` with the same `messages`, `watch`, `images`, `answer`, `cancel`, `read-now`, `work` and `subagents` routes. Moving a run changes where it works, not which account it uses.
- **Cloud sign-in:** ChatGPT keeps `/v1/login`, `/v1/login/token` and `/v1/limits`. Claude uses `/v1/claude/login`, `/v1/claude/login/token` and `/v1/claude/limits`. The server owns refresh after handover. A pod can get only the access token for its active turn via `/v1/runner/runs/{run}/token` or `/v1/runner/runs/{run}/claude-token`. Either can POST a rejected-token fingerprint to request a refresh; an older server accepts that only for Claude.
- **Upgrade:** Deploy the matching server and runner with [migration 0038](crates/server/migrations/0038_provider_logins.sql) before using Claude in the cloud. The original ChatGPT logins remain in place. The client checks for Claude support before sending a Claude run to an older server.

See the [scripted runs](crates/service/tests/runs.rs), sign-in tests for [ChatGPT](crates/runner-core/tests/chatgpt.rs) and [Claude](crates/runner-core/tests/claude.rs), [pod tests](crates/runner/tests/pod.rs) and [shared server contract](crates/api/src/contract.rs) for executable examples.
