# ChatGPT and Claude in Grateful

Sign in to either account or both in the desktop app. In the CLI, use `runner login chatgpt` and `runner login claude` separately. Choose a model in the app or with `runner run --model <id> "task"`. `runner logout chatgpt` and `runner logout claude` each affect only the named account.

The saved model selects the provider: `claude-` IDs use Claude Code; existing ChatGPT model IDs keep working. If only one account is available, a **new** run with no explicit model can use it. A saved run or explicit model never silently switches subscriptions. Changing the model explicitly sends the next turn, including the portable conversation history, to the selected provider.

## Provider requests

These are the calls the code makes, not a guarantee that a particular subscription permits them. The Claude integration uses the branch's Claude Code OAuth client and CLI-specific Messages headers, not an Anthropic API key or a separately registered Grateful client. The tests use simulated issuers and model streams; they do not establish approval for third-party subscription access or live account availability.

| Feature | ChatGPT | Claude Code |
| --- | --- | --- |
| Sign-in | Rig's ChatGPT OAuth browser flow or `--device-code`; exchange at `/oauth/token`. | OAuth `/oauth/authorize` with PKCE. Paste `code#state`; the app checks the state and ten-minute expiry before exchanging it at `/v1/oauth/token`. No device-code poll. |
| Refresh and sign-out | Rig refreshes the stored grant. Sign-out attempts revocation and forgets it. | Rotates the refresh token under a lock. A Messages 401 triggers one refresh and retry for the rejected token. Sign-out forgets the grant without a provider revocation call. |
| Models and effort menu | `GET /backend-api/codex/models?client_version=…` supplies visible models, supported effort levels, defaults and image support. | `GET /v1/models` with `after_id` pagination. Model capabilities take precedence over Rig's catalog; built-in choices remain available when discovery fails. |
| Streaming replies | `POST /backend-api/codex/responses` with `input`. Reads Responses events. | `POST /v1/messages?beta=true` with `system` and `messages`. Reads Messages content blocks and deltas. |
| Reasoning | `reasoning.summary: auto` and optional `reasoning.effort`; replays encrypted reasoning on compatible turns. | Adaptive `thinking` with `output_config.effort`, or `thinking.budget_tokens` presets on budget-based models. Preserves signed thinking blocks for compatible turns. |
| Tools, plans, MCP and subagents | Function definitions use `parameters`; calls and results use `function_call` and `function_call_output`. | Definitions use `input_schema`; assistant `tool_use` blocks pair by ID with user `tool_result` blocks. |
| Approval review | Strict JSON schema in `text.format`. | The same schema in `output_config.format`. Both accept `allow`, `deny` or `ask`. A failed review cannot approve a command. |
| Images | `input_image` with image data. | `image` blocks with a base64 source. Both describe missing images in text and retry without images if rejected. |
| Web and citations | Hosted `web_search` with `external_web_access: false`; the stream can report search, open-page and find-in-page actions. URL citations come from text annotations. | Hosted `web_search_20250305`, up to five uses per request. Replays `server_tool_use` and search results on `pause_turn`. Citations come from text blocks. There is no separate page-fetch tool. |
| Session and prompt cache | `prompt_cache_key` and `session-id`. | Ephemeral cache controls and `x-claude-code-session-id`. Each subagent has its own session on both providers. |
| Long conversations | `context_management` requests compaction at 240,000 input tokens. | On supported models, `context_management.edits` requests `compact_20260112` at 150,000 input tokens. |
| Plan usage and retries | `GET /backend-api/wham/usage` reads primary and secondary windows. Plan-limit errors stop the turn. | `GET /api/oauth/usage` reads `five_hour` and `seven_day`. Unified rate-limit headers distinguish a rejected plan from a transient throttle. |

The [shared model loop](crates/runner-core/src/model.rs) handles streaming, cancellation, retry and display links. [ChatGPT](crates/runner-core/src/chatgpt.rs) and [Messages](crates/runner-core/src/claude/messages.rs) supply the wire formats. [History replay](crates/runner-core/src/event.rs) uses a compacted turn only if its API, provider and model match. Otherwise it reconstructs the conversation from saved text, images and tool calls/results, not private reasoning, opaque search data or display-only source footers.

## Grateful APIs used by both

- **Work and permissions:** The same agent runs file edits, shell commands, background processes, plans, MCP, setup, skills, Git and subagent controls. Both use the same sandbox, reviewer policy and user prompts. Subagents can choose models and effort from the run's subscription. To resume a saved child after switching providers, switch the run back to that child's provider.
- **Runs:** Local runs use the service and SQLite. Cloud runs use `/v1/runs` and `/v1/runs/{run}` with the same `messages`, `watch`, `images`, `answer`, `cancel`, `read-now`, `work` and `subagents` routes. Moving a run changes where it works, not which account it uses.
- **Cloud sign-in:** ChatGPT keeps `/v1/login`, `/v1/login/token` and `/v1/limits`. Claude uses `/v1/claude/login`, `/v1/claude/login/token` and `/v1/claude/limits`. The server owns refresh after handover. A pod can get only the access token for its active turn via `/v1/runner/runs/{run}/token` or `/v1/runner/runs/{run}/claude-token`. Claude can POST a rejected-token fingerprint to request a refresh.
- **Upgrade:** Deploy the matching server and runner with [migration 0038](crates/server/migrations/0038_provider_logins.sql) before using Claude in the cloud. The original ChatGPT logins remain in place. The client checks for Claude support before sending a Claude run to an older server.

See the [scripted runs](crates/service/tests/runs.rs), [sign-in tests](crates/runner-core/tests/claude.rs) and [shared server contract](crates/api/src/contract.rs) for executable examples.
