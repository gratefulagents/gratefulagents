/**
 * Client-side Slack app-manifest generator. It fills in the app name while
 * keeping the supported bot scopes and event subscriptions.
 *
 * Create the app from the output at https://api.slack.com/apps → Create New App
 * → From a manifest. It sets every scope, event, and feature the connector uses
 * (Socket Mode, the agent Messages tab, agent sessions with Slack's native stop
 * button, streamed markdown replies, the App Home tab, Block Kit interactivity).
 *
 * Existing apps created from an older manifest keep working; re-applying the
 * manifest (App settings → App Manifest) adds the `agent_session_stopped`
 * subscription that enables the stop button, and the `message.channels` /
 * `message.groups` subscriptions that let a thread reply continue a
 * conversation without a new @mention. Both subscriptions are covered by the
 * history scopes the app already holds, so no reinstall is needed.
 */
export function buildSlackManifest(appName: string): string {
  const name = ((appName || "").trim() || "My Agent").slice(0, 35);
  const quoted = JSON.stringify(name);

  return `# Slack app manifest for a personal agent (Socket Mode, no webhooks).
display_information:
  name: ${quoted}
  description: My personal AI agent in Slack.

features:
  bot_user:
    display_name: ${quoted}
    always_online: true
  agent_view:
    agent_description: DM me a task, or @mention me in a channel.
    suggested_prompts:
      - title: Tour the repository
        message: Give me a short tour of this repository. What does it do and how is it organized?
      - title: Review open pull requests
        message: Summarize the open pull requests in this repository and what each one still needs.
      - title: Summarize a channel
        message: Summarize the recent activity in the channel I'm viewing.
  app_home:
    home_tab_enabled: true
    messages_tab_enabled: true
    messages_tab_read_only_enabled: false

oauth_config:
  scopes:
    bot:
      - app_mentions:read
      - assistant:write
      - channels:history
      - channels:read
      - chat:write
      - files:read
      - groups:history
      - groups:read
      - im:history
      - im:read
      - im:write
      - mpim:history
      - mpim:read
      - reactions:write
      - users:read
    user:
      - search:read

settings:
  event_subscriptions:
    bot_events:
      - agent_session_stopped
      - app_mention
      - app_context_changed
      - app_home_opened
      - message.channels
      - message.groups
      - message.im
  interactivity:
    is_enabled: true
  socket_mode_enabled: true
  org_deploy_enabled: false
  token_rotation_enabled: false
`;
}
