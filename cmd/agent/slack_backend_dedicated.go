package main

import (
	"context"
	"log"

	internalslack "github.com/gratefulagents/gratefulagents/internal/slack"
	slackgo "github.com/slack-go/slack"
	"github.com/slack-go/slack/slackevents"
)

// dedicatedSlackBackend serves a single SlackAgent with its own dedicated Slack
// app: every event on the socket belongs to this one owner.
type dedicatedSlackBackend struct {
	cfg         slackConnectorConfig
	web         *internalslack.Client
	botUserID   string
	ownerUserID string
	teamID      string
	// botDMChannelID is the owner<->bot control DM, resolved at startup.
	botDMChannelID string
	// orch handles owner commands (create/wake AgentRuns, stream replies). It is
	// nil when its dependencies (Postgres/CRD client) are unavailable.
	orch *slackOrchestrator
}

// allowTeam rejects events and interactions that do not match the workspace
// authenticated by the bot token. This also fails closed if an app-level token
// from another Slack app is accidentally combined with the connection.
func (b *dedicatedSlackBackend) allowTeam(teamID string) bool {
	return b.teamID != "" && teamID == b.teamID
}

// routerConfig snapshots the identities the router needs for the current event.
func (b *dedicatedSlackBackend) routerConfig() internalslack.RouterConfig {
	return internalslack.RouterConfig{
		OwnerUserID:    b.ownerUserID,
		BotUserID:      b.botUserID,
		BotDMChannelID: b.botDMChannelID,
		Commanders:     b.cfg.Commanders,
	}
}

func (b *dedicatedSlackBackend) handleMessage(ctx context.Context, msg internalslack.InboundMessage) {
	msg.FollowsThread = b.orch != nil && b.orch.followsThread(ctx, msg)
	dispatchSlackDecision(ctx, b.web, b.cfg.AgentName, b.orch, internalslack.Route(msg, b.routerConfig()))
}

func (b *dedicatedSlackBackend) handleInteraction(ctx context.Context, callback slackgo.InteractionCallback) {
	if b.orch == nil {
		return
	}
	b.orch.handleInteraction(ctx, callback)
}

func (b *dedicatedSlackBackend) validateViewSubmission(
	ctx context.Context, callback slackgo.InteractionCallback,
) map[string]string {
	if b.orch == nil {
		return nil
	}
	return b.orch.validateOperationalSubmission(ctx, callback)
}

// handleSessionStopped forwards Slack's stop button to the orchestrator, which
// interrupts the thread's run.
func (b *dedicatedSlackBackend) handleSessionStopped(ctx context.Context, e *slackevents.AgentSessionStoppedEvent) {
	if b.orch == nil {
		return
	}
	b.orch.handleSessionStopped(ctx, e)
}

func (b *dedicatedSlackBackend) handleAppHome(ctx context.Context, userID string) {
	if b.orch == nil {
		return
	}
	b.orch.handleAppHome(ctx, userID)
}

// dispatchSlackDecision acts on a routing decision by enqueuing it to the
// owning orchestrator's conversation worker, which serializes and coalesces the
// conversation's turns. Shared by the dedicated and workspace backends.
func dispatchSlackDecision(
	ctx context.Context, web *internalslack.Client, name string, orch *slackOrchestrator, d internalslack.Decision,
) {
	switch d.Kind {
	case internalslack.RouteCommand:
		if orch == nil {
			log.Printf("slack connector %s: %s in %s ignored (handling disabled)", name, d.Kind, d.ChannelID)
			return
		}
		// Dedupe Slack redeliveries of the same message so a retry doesn't spawn
		// a second run.
		if !orch.claimEvent(ctx, d.ChannelID, d.MessageTS) {
			log.Printf("slack connector %s: skipping already-handled message %s/%s", name, d.ChannelID, d.MessageTS)
			return
		}
		// Controls (!status, !stop, !help) are answered here, ahead of the
		// conversation queue, so they work while a turn is running.
		if !orch.prepareDecision(ctx, &d) {
			return
		}
		orch.enqueueConversation(ctx, d)
	case internalslack.RouteDecline:
		// Explicit invocation by someone not allowed to command this agent.
		// Stay completely silent — no reply, no ephemeral — so the agent never
		// reveals itself or its policy to unauthorized senders. The decline is
		// only logged (including ReasonOwnerUnknown, which means the connector
		// has no owner Slack user ID configured and declines everyone).
		log.Printf("slack connector %s: silently declined message from %s in %s (%s)",
			name, d.UserID, d.ChannelID, d.Reason)
	default:
		log.Printf("slack connector %s: ignored message in %s (%s)", name, d.ChannelID, d.Reason)
	}
}
