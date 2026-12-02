package main

import (
	"context"
	"encoding/json"
	"log"
	"slices"
	"strings"

	internalslack "github.com/gratefulagents/gratefulagents/internal/slack"
	"github.com/gratefulagents/gratefulagents/internal/store"
)

// Progress card titles.
const (
	slackProgressWorking  = "Working on it"
	slackProgressFinished = "Finished"
	slackProgressStopped  = "Stopped"
	slackProgressFailed   = "Ended without a reply"
)

// slackProgressDetailRunes bounds the input summary shown next to a step.
const slackProgressDetailRunes = 80

// slackActivityDetail is the part of a persisted activity event the progress
// card reads (the SDK's ContentEvent, stored verbatim as the event detail).
type slackActivityDetail struct {
	Type         string `json:"type"`
	Message      string `json:"message"`
	Tool         string `json:"tool"`
	ToolUseID    string `json:"tool_use_id"`
	ParentCallID string `json:"parent_call_id"`
	IsError      bool   `json:"is_error"`
}

// progressSteps folds a turn's activity events into the steps shown on the
// progress card: one step per top-level tool call, completed (or failed) by
// its tool_end. Tool calls made inside a sub-agent are left out — the
// delegation itself is the step — so the card stays a summary, not a log.
type progressSteps struct {
	steps []internalslack.ProgressStep
	index map[string]int
	// detailed adds each tool's input summary (a command, a path) to its
	// title. It is only set for private conversations: those summaries can
	// carry source or secrets and must not reach a shared channel.
	detailed bool
}

// apply folds one activity event in and reports whether the steps changed.
func (p *progressSteps) apply(ev store.ActivityEvent) bool {
	if ev.EventType != "tool_start" && ev.EventType != "tool_end" {
		return false
	}
	var d slackActivityDetail
	if json.Unmarshal(ev.Detail, &d) != nil || d.ParentCallID != "" || d.ToolUseID == "" {
		return false
	}
	if p.index == nil {
		p.index = map[string]int{}
	}
	i, known := p.index[d.ToolUseID]
	if ev.EventType == "tool_start" {
		title := slackToolTitle(d.Tool)
		if known || title == "" {
			return false
		}
		if summary := strings.Join(strings.Fields(d.Message), " "); p.detailed && summary != "" {
			title += ": " + truncateText(summary, slackProgressDetailRunes)
		}
		p.index[d.ToolUseID] = len(p.steps)
		p.steps = append(p.steps, internalslack.ProgressStep{
			ID: d.ToolUseID, Title: title, Status: internalslack.ProgressRunning,
		})
		return true
	}
	if !known || p.steps[i].Status != internalslack.ProgressRunning {
		return false
	}
	p.steps[i].Status = internalslack.ProgressComplete
	if d.IsError {
		p.steps[i].Status = internalslack.ProgressError
	}
	return true
}

// settle closes every step still marked running, for the card's final state.
func (p *progressSteps) settle() {
	for i := range p.steps {
		if p.steps[i].Status == internalslack.ProgressRunning {
			p.steps[i].Status = internalslack.ProgressComplete
		}
	}
}

// slackToolTitle is the reader-facing name of a tool call. It returns "" for
// calls that are not worth a step (the finish call that ends the turn).
func slackToolTitle(tool string) string {
	name := strings.TrimSpace(tool)
	lower := strings.ToLower(name)
	switch {
	case name == "":
		return ""
	case lower == "finish":
		return ""
	case strings.Contains(lower, "bash") || lower == "shell":
		return "Running a command"
	case lower == "read" || lower == "read_file":
		return "Reading a file"
	case lower == "edit" || lower == "write" || lower == "multiedit" || lower == "apply_patch":
		return "Editing files"
	case lower == "grep" || lower == "glob" || lower == "search":
		return "Searching the code"
	case lower == "agent" || strings.HasPrefix(lower, "agent_"):
		return "Delegating to a sub-agent"
	case strings.Contains(lower, "websearch") || strings.Contains(lower, "web_search"):
		return "Searching the web"
	case strings.HasPrefix(lower, "slack_"):
		return "Reading Slack"
	default:
		return "Using " + name
	}
}

// turnProgress keeps one turn's progress card in the Slack thread current: a
// plan block posted once the agent starts using tools and edited in place as
// steps start and finish. It is presentation only — every failure is logged
// and the turn carries on without a card.
type turnProgress struct {
	o      *slackOrchestrator
	w      replyWatch
	cursor int64
	steps  progressSteps
	ts     string // the card's message ts once posted
	off    bool
}

// newTurnProgress prepares the card for a turn. Gated turns get none: nothing
// about a held reply should reach the channel before the owner approves it.
func (o *slackOrchestrator) newTurnProgress(w replyWatch) *turnProgress {
	return &turnProgress{
		o: o, w: w, cursor: w.activityBaseline,
		steps: progressSteps{detailed: !isPublicSurface(w.channelType)},
		off:   w.gate || o.web == nil || o.store == nil || o.progressUnsupported.Load(),
	}
}

// poll reads the run's new activity and posts or edits the card when the
// steps changed.
func (p *turnProgress) poll(ctx context.Context) {
	if p.off {
		return
	}
	sess, err := p.o.store.GetSessionByRun(ctx, p.w.runName, p.o.namespace)
	if err != nil || sess == nil {
		return // the session may not exist yet on a fresh run
	}
	events, err := p.o.store.GetActivityEventsSince(ctx, sess.ID, p.cursor)
	if err != nil {
		return
	}
	changed := false
	for _, ev := range events {
		if ev.ID > p.cursor {
			p.cursor = ev.ID
		}
		changed = p.steps.apply(ev) || changed
	}
	if changed {
		p.publish(ctx, slackProgressWorking)
	}
}

// finish writes the card's final state. A turn that never used a tool has no
// card and gets none now.
func (p *turnProgress) finish(ctx context.Context, title string) {
	if p.off || p.ts == "" {
		return
	}
	p.steps.settle()
	p.publish(ctx, title)
}

func (p *turnProgress) publish(ctx context.Context, title string) {
	steps := p.steps.steps
	blocks := internalslack.BuildProgressBlocks(title, steps, 0)
	fallback := internalslack.ProgressFallbackText(title, steps)
	if p.ts != "" {
		if err := p.o.web.UpdateMessageAsBot(ctx, p.w.channelID, p.ts, fallback, blocks...); err != nil {
			log.Printf("slack connector %s: updating progress for %s: %v", p.o.agentName, p.w.runName, err)
		}
		return
	}
	ts, err := p.o.web.PostMessageAsBotBlocks(ctx, p.w.channelID, fallback, p.w.threadTS, blocks...)
	if err != nil {
		log.Printf("slack connector %s: progress card for %s unavailable: %v", p.o.agentName, p.w.runName, err)
		p.off = true
		if strings.Contains(err.Error(), "invalid_blocks") {
			// The workspace does not render plan blocks; stop trying.
			p.o.progressUnsupported.Store(true)
		}
		return
	}
	p.ts = ts
}

// activityBaseline returns the newest activity event id of a run, so a turn's
// progress card only shows work done after the turn began.
func (o *slackOrchestrator) activityBaseline(ctx context.Context, runName string) int64 {
	if o.store == nil {
		return 0
	}
	sess, err := o.store.GetSessionByRun(ctx, runName, o.namespace)
	if err != nil || sess == nil {
		return 0
	}
	events, err := o.store.GetRecentActivity(ctx, sess.ID, 1)
	if err != nil || len(events) == 0 {
		return 0
	}
	return events[0].ID
}

// currentSteps returns the steps of a run's most recent activity, oldest
// first, for the !status reply.
func (o *slackOrchestrator) currentSteps(ctx context.Context, runName string) []internalslack.ProgressStep {
	if o.store == nil {
		return nil
	}
	sess, err := o.store.GetSessionByRun(ctx, runName, o.namespace)
	if err != nil || sess == nil {
		return nil
	}
	events, err := o.store.GetRecentActivity(ctx, sess.ID, 50)
	if err != nil {
		return nil
	}
	var steps progressSteps
	for _, ev := range slices.Backward(events) { // newest first → oldest first
		steps.apply(ev)
	}
	return steps.steps
}
