# ChatGPT and Claude in gratefulagents

Open **Settings** in the sidebar or press **⌘,** to sign in to either account or both. Each card shows where the sign-in works, an email or shortened account ID when available, and the usage windows and reset times the provider reports. **Refresh** checks both subscriptions without sending a prompt. Sign-out asks for confirmation and names the places it affects. A shared server sign-in appears once; a separate local Claude Code profile is shown separately.

In the CLI, use `runner login chatgpt` and `runner login claude` separately. Choose a model in the app or with `runner run --model <id> "task"`. `runner logout chatgpt` and `runner logout claude` each affect only the named provider.

**Local Claude runs need Claude Code installed** in `~/.local/bin`, `/opt/homebrew/bin`, `/usr/local/bin` or `/usr/bin`. gratefulagents checks the login account’s home, even when the app has a different `HOME`. It follows the native installer’s symlink and checks again on each use. It does not search the project’s `PATH`. Claude Code signs in to a private gratefulagents profile, without changing your terminal profile or using an API key. ChatGPT does not require Claude Code.

The saved model selects the provider: `claude-` IDs use Claude Code; existing ChatGPT model IDs keep working. If only one account is available, a **new** run with no explicit model can use it. A saved run or explicit model never silently switches subscriptions. Changing the model explicitly sends the next turn, including the portable conversation history, to the selected provider.

## Inspect the prompt

```sh
runner debug prompt --dir .
runner debug prompt --model claude-sonnet-4-6 --json
runner debug prompt --subagent --json
```

This previews the first request in a local folder. It reads the saved defaults, command rules, standing instructions, project `AGENTS.md` and skill listings. It doesn't open the run database, sign in, start MCP servers, execute a command in the project or call a model. The summary measures sections before redaction. The token count is a rough estimate (four bytes per token), not provider usage. `--json` includes the redacted Responses body or Claude Code system file text, input and SDK tool definitions. Paths, rules, skill listings and editable instructions are replaced with labels. Model IDs and effort settings are visible. No live model catalogue, MCP tools or conversation are included.

[Prompt assembly](crates/runner-core/src/prompts.rs) combines [built-in templates](crates/runner-core/src/prompts) and environment policy into the system prompt. Editable instructions and skill metadata come before the conversation as labeled user context, rebuilt on each request and not saved as a user's message. The reviewer receives its own policy and structured input. Only the main agent can delegate; it works alone by default and gets the management tools once a child exists. Consecutive built-in file and image reads can overlap in groups of four. Results stay in call order and no group crosses a different tool or permission request.

## Provider requests

The table describes **local** runs. The [Rust bridge](crates/runner-core/src/claude/code.rs) uses Claude Code's SDK protocol over standard input and output. Each turn gets an isolated working folder and a clean environment. With a [Claude Code profile](crates/runner-core/src/claude/code/profile.rs), the client owns the credentials. gratefulagents passes the chosen model ID, checks the model in the reply and stops on a mismatch. It does not translate an unknown model to Sonnet or retry through a separately billed API.

| Feature | ChatGPT | Claude Code |
| --- | --- | --- |
| Sign-in | Rig's ChatGPT OAuth browser flow or `--device-code`; exchange at `/oauth/token`. | `claude auth login --claudeai`, then `claude auth status --json` to confirm a first-party subscription, not an API key or Console account. |
| Refresh and sign-out | Rig refreshes the stored grant. Sign-out attempts revocation and forgets it. | Claude Code refreshes its own session. `claude auth logout` applies only to the gratefulagents profile. |
| Models and effort menu | `GET /backend-api/codex/models?client_version=…` supplies visible models, supported effort levels, defaults and image support. | SDK `initialize` lists enabled models, `resolvedModel` and `supportedEffortLevels`. Built-in choices remain available when discovery fails. |
| Streaming replies | `POST /backend-api/codex/responses` with `input`. Reads Responses events. | `claude -p --input-format=stream-json --output-format=stream-json --include-partial-messages`. Reads Messages deltas inside `stream_event`, not the duplicate transcript. |
| Reasoning | `reasoning.summary: auto` and optional `reasoning.effort`; replays encrypted reasoning on compatible turns. | `--effort` for adaptive models, `MAX_THINKING_TOKENS` for budget-based models. Shows streamed thinking when provided. |
| Tools, plans, MCP and subagents | Function definitions use `parameters`; calls and results use `function_call` and `function_call_output`. | SDK MCP `tools/list` advertises the gratefulagents `inputSchema` definitions. `mcp__gratefulagents__…` calls return to gratefulagents at `tool_use`. The CLI cannot run the gratefulagents tools or use its own shell. |
| Approval review | Strict JSON schema in `text.format`. | `--json-schema` with the same schema. Only a successful `structured_output` counts. Both accept `allow`, `deny` or `ask`. A failed review cannot approve a command. |
| Images | `input_image` with image data. | `image` blocks with a base64 source. Both describe missing images in text and retry without images if rejected. |
| Web search | `web_search` is an ordinary gratefulagents function. No hosted search tool. | `mcp__gratefulagents__web_search` hands the query back to gratefulagents. Claude Code's own tools are off. |
| Session and prompt cache | `prompt_cache_key` and `session-id`. | `--session-id` derived from the run or subagent ID. `--no-session-persistence`; gratefulagents supplies readable history and images each turn. The client manages caching. |
| Long conversations | `context_management` requests compaction at 240,000 input tokens. | `--autocompact` on supported models. Local CLI compaction is not a persisted gratefulagents history checkpoint. |
| Plan usage and retries | `GET /backend-api/wham/usage` reads primary and secondary windows. Plan-limit errors stop the turn. | SDK `get_usage` reads `rate_limits.five_hour` and `seven_day` with `skip_behaviors` enabled. The CLI reports failures through `result` and `api_error_status`. |

The [shared model loop](crates/runner-core/src/model.rs) handles streaming, cancellation, retry and display links. [ChatGPT](crates/runner-core/src/chatgpt.rs) and [Messages](crates/runner-core/src/claude/messages.rs) supply the wire formats. [History replay](crates/runner-core/src/event.rs) uses a compacted turn only if its API, provider and model match. Otherwise it reconstructs the conversation from saved text, images and tool calls/results, not private reasoning, opaque search data or display-only source footers.

**Shareable Claude sign-in:** A local CLI profile cannot be handed to a server. For a shareable grant use **Use a sign-in code** or `runner login claude --paste-code`. gratefulagents checks the OAuth state and ten-minute expiry, then exchanges the code with PKCE at `/v1/oauth/token`. It serializes refresh and retries a rejected token once. This path uses `GET /v1/models` and `GET /api/oauth/usage`. For local inference it gives the installed client only the short-lived access token over a private pipe, with an empty temporary config. Sign-out forgets the grant.

**Cloud difference:** Pods have no trusted Claude Code executable. They still use OAuth with `POST /v1/messages?beta=true` and do not launch a client inside the workspace. The native Messages equivalents are `thinking`/`output_config.effort`, `input_schema`, `tool_use`/`tool_result`, `output_config.format`, `x-claude-code-session-id` and `context_management.edits` (`compact_20260112`). Native replies may contain signed thinking, citations, server tool results and resumable `pause_turn` blocks. **An account or model that requires the official client may work locally but reject this cloud transport.** There is no API-key fallback.

## gratefulagents APIs used by both

- **Web search:** On the Mac and in pods, [the gratefulagents search tool](crates/runner-core/src/tools/web.rs) sends the approved query to DuckDuckGo. Only if DuckDuckGo blocks it does gratefulagents send the same query to [Mwmbl](https://mwmbl.org/). Neither search needs an API key or the model's credentials. The reviewer checks each new query. The run shows the query, up to eight titles, links and snippets, and whether Mwmbl answered. gratefulagents doesn't follow redirects, open result pages or fall back to a model provider.
- **Work and permissions:** The same agent runs file edits, shell commands, background processes, plans, MCP, setup, skills, Git and subagent controls. Both use the same sandbox, reviewer policy and user prompts. Subagents can choose models and effort from the run's subscription. To resume a saved child after switching providers, switch the run back to that child's provider.
- **Runs:** Local runs use the service and SQLite. Cloud runs use `/v1/runs` and `/v1/runs/{run}` with the same `messages`, `watch`, `images`, `answer`, `cancel`, `read-now`, `work` and `subagents` routes. Moving a run changes where it works, not which account it uses.
- **Cloud sign-in:** ChatGPT keeps `/v1/login`, `/v1/login/token` and `/v1/limits`. Claude uses `/v1/claude/login`, `/v1/claude/login/token` and `/v1/claude/limits`. The server owns refresh after handover. A pod can get only the access token for its active turn via `/v1/runner/runs/{run}/token` or `/v1/runner/runs/{run}/claude-token`. Claude can POST a rejected-token fingerprint to request a refresh.
- **Upgrade:** Deploy the matching server and runner with [migration 0038](crates/server/migrations/0038_provider_logins.sql) before using Claude in the cloud. The original ChatGPT logins remain in place. The client checks for Claude support before sending a Claude run to an older server.

See the [bridge tests](crates/runner-core/src/claude/code/tests.rs), [scripted runs](crates/service/tests/runs.rs), [sign-in tests](crates/runner-core/tests/claude.rs) and [shared server contract](crates/api/src/contract.rs) for executable examples. To check an installed client against a local server with a made-up token, run `cargo test --locked -p runner-core --lib installed_with_loopback_only -- --ignored --nocapture`.
