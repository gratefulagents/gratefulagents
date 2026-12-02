import { describe, expect, it } from "vitest";

import { buildSlackManifest } from "./slackManifest";

describe("buildSlackManifest", () => {
  it("uses Slack's Agent messaging experience and current lifecycle events", () => {
    const manifest = buildSlackManifest("Release Agent");

    expect(manifest).toContain("  agent_view:\n    agent_description:");
    expect(manifest).not.toContain("assistant_view:");
    expect(manifest).toContain("      - app_home_opened");
    expect(manifest).toContain("      - app_context_changed");
    expect(manifest).toContain("      - agent_session_stopped");
    expect(manifest).toContain("      - message.im");
    expect(manifest).not.toContain("assistant_thread_started");
    expect(manifest).not.toContain("assistant_thread_context_changed");
  });

  it("subscribes to channel messages so thread replies continue a conversation", () => {
    const manifest = buildSlackManifest("Release Agent");

    expect(manifest).toContain("      - message.channels");
    expect(manifest).toContain("      - message.groups");
    // Group DMs stay mention-only: every message there would otherwise be a turn.
    expect(manifest).not.toContain("      - message.mpim");
  });

  it("requests the bot read scopes and optional user search scope used by agent tools", () => {
    const manifest = buildSlackManifest("Release Agent");

    expect(manifest).toContain("      - channels:history");
    expect(manifest).toContain("      - groups:history");
    expect(manifest).toContain("      - files:read");
    expect(manifest).toContain("      - users:read");
    expect(manifest).toContain("    user:\n      - search:read");
  });

  it("pins non-contextual suggested prompts to the Messages tab", () => {
    const manifest = buildSlackManifest("Release Agent");

    expect(manifest).toContain("    suggested_prompts:");
    expect(manifest).toContain("      - title: Tour the repository");
    expect(manifest).toContain("      - title: Review open pull requests");
    expect(manifest).toContain("      - title: Summarize a channel");
    // Prompts for the removed inbox-monitoring feature must not come back.
    expect(manifest).not.toContain("needs my attention");
    expect(manifest).not.toContain("Draft a reply");
  });

  it("keeps operational controls in Home and modals, without slash commands", () => {
    const manifest = buildSlackManifest("Release Agent");
    expect(manifest).toContain("    home_tab_enabled: true");
    expect(manifest).toContain("  interactivity:\n    is_enabled: true");
    expect(manifest).not.toContain("slash_commands:");
    expect(manifest).not.toContain("      - commands");
  });

  it("quotes and limits the Slack app name", () => {
    const rawName = '  Agent: "production" with a very long name  ';
    const quoted = JSON.stringify(rawName.trim().slice(0, 35));
    const manifest = buildSlackManifest(rawName);

    expect(manifest).toContain(`  name: ${quoted}`);
    expect(manifest).toContain(`    display_name: ${quoted}`);
  });
});
