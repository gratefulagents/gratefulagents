package main

import (
	"context"
	"errors"
	"fmt"
	"log"
	"regexp"
	"strings"
	"time"

	platformv1alpha1 "github.com/gratefulagents/gratefulagents/api/platform/v1alpha1"
	triggersv1alpha1 "github.com/gratefulagents/gratefulagents/api/triggers/v1alpha1"
	internalslack "github.com/gratefulagents/gratefulagents/internal/slack"
	"github.com/gratefulagents/gratefulagents/internal/store/postgres/sqlc"
	"sigs.k8s.io/controller-runtime/pkg/client"
)

// In-conversation commands. A message whose first word is one of these is a
// control, not a task: it is answered straight from the event handler instead
// of the conversation queue, so !status and !stop work while a turn is still
// running. !new is the exception — it only marks the message as starting a
// fresh run and then flows through the queue like any other task.
const (
	slackCmdHelp   = "!help"
	slackCmdStatus = "!status"
	slackCmdStop   = "!stop"
	slackCmdNew    = "!new"
)

const slackHelpText = "*Talking to me*\n" +
	"• @mention me in a channel, or DM me, with a task. Reply in the thread to follow up; " +
	"no new mention is needed while I'm active there.\n" +
	"• Start a thread reply with `(aside)` when it is not meant for me.\n" +
	"*Commands* (first word of a message)\n" +
	"• `!status` — what I'm doing in this conversation, shown only to you.\n" +
	"• `!stop` — interrupt the current turn. The conversation stays resumable.\n" +
	"• `!new <task>` — start a fresh run here instead of continuing the current one.\n" +
	"• `!help` — this message.\n" +
	"*Options* (anywhere in a message that starts a run)\n" +
	"• `repo=owner/name` — work in another repository configured for this agent.\n" +
	"• `branch=name` — start from that base branch."

// slackTurnOption matches an inline repo=/branch= option. Slack rewrites bare
// URLs as <url> or <url|label>, so the value may be wrapped.
var slackTurnOption = regexp.MustCompile(`(?i)(^|\s)(repo|branch)=(<[^>\s]+>|[^\s<>]+)`)

// splitSlackCommand splits a leading command word from a message. verb is ""
// when the message does not start with a known command.
func splitSlackCommand(text string) (verb, rest string) {
	trimmed := strings.TrimSpace(text)
	first, rest, _ := strings.Cut(trimmed, " ")
	if nl := strings.IndexByte(first, '\n'); nl >= 0 {
		first, rest = first[:nl], trimmed[nl+1:]
	}
	switch v := strings.ToLower(first); v {
	case slackCmdHelp, slackCmdStatus, slackCmdStop, slackCmdNew:
		return v, strings.TrimSpace(rest)
	}
	return "", trimmed
}

// parseTurnOptions extracts inline repo=/branch= options from a message and
// returns the text without them. Options inside code spans or code blocks are
// left alone so pasted code is never mistaken for one.
func parseTurnOptions(text string) (clean, repo, branch string) {
	segments := strings.Split(text, "`")
	for i := 0; i < len(segments); i += 2 { // even segments are outside code
		segments[i] = slackTurnOption.ReplaceAllStringFunc(segments[i], func(match string) string {
			m := slackTurnOption.FindStringSubmatch(match)
			value := m[3]
			if strings.HasPrefix(value, "<") {
				value, _, _ = strings.Cut(strings.Trim(value, "<>"), "|")
			}
			if strings.EqualFold(m[2], "repo") {
				repo = value
			} else {
				branch = value
			}
			return m[1]
		})
	}
	return strings.TrimSpace(strings.Join(segments, "`")), repo, branch
}

// matchConfiguredRepository resolves a repo= value to one of the agent's
// configured repositories: by URL, by owner/name, or by bare name when that is
// unambiguous. Matching is case-insensitive.
func matchConfiguredRepository(configured []string, want string) (string, bool) {
	normalize := func(s string) string {
		return strings.ToLower(strings.TrimSuffix(strings.Trim(internalslack.RepositoryLabel(s), "/"), ".git"))
	}
	want = normalize(want)
	if want == "" {
		return "", false
	}
	var byName []string
	for _, repo := range configured {
		label := normalize(repo)
		if label == want {
			return repo, true
		}
		if _, name, ok := strings.Cut(label, "/"); ok && name == want {
			byName = append(byName, repo)
		}
	}
	if len(byName) == 1 {
		return byName[0], true
	}
	return "", false
}

// errSlackOptionRepo is the user-facing rejection for a repo= value that does
// not name one of the agent's configured repositories.
var errSlackOptionRepo = errors.New("repo= must name one of this agent's configured repositories")

// applyTurnOptions applies a message's repo=/branch= options to the defaults a
// fresh run starts from. Only configured repositories can be chosen.
func applyTurnOptions(
	defaults triggersv1alpha1.AgentRunDefaults, d internalslack.Decision,
) (triggersv1alpha1.AgentRunDefaults, error) {
	if d.Repo == "" && d.Branch == "" {
		return defaults, nil
	}
	repo := ""
	if d.Repo != "" {
		match, ok := matchConfiguredRepository(configuredRepositories(defaults), d.Repo)
		if !ok {
			return defaults, errSlackOptionRepo
		}
		repo = match
	}
	return slackSelectedDefaults(defaults, repo, d.Branch)
}

// prepareDecision interprets a routed command before it is queued. It returns
// false when the message was a control that has been fully handled here.
// Otherwise d carries the task text with any !new marker and inline options
// stripped into its ForceNew/Repo/Branch fields.
func (o *slackOrchestrator) prepareDecision(ctx context.Context, d *internalslack.Decision) bool {
	verb, rest := splitSlackCommand(d.Text)
	switch verb {
	case slackCmdHelp, slackCmdStatus, slackCmdStop:
		if o.outsideTriggerChannel(ctx, *d) {
			return false
		}
		switch verb {
		case slackCmdHelp:
			o.replyPrivately(ctx, *d, slackHelpText)
		case slackCmdStatus:
			o.replyPrivately(ctx, *d, o.conversationStatus(ctx, *d))
		case slackCmdStop:
			o.stopConversation(ctx, *d)
		}
		return false
	case slackCmdNew:
		d.ForceNew = true
		d.Text = rest
	}
	d.Text, d.Repo, d.Branch = parseTurnOptions(d.Text)
	return true
}

// outsideTriggerChannel reports whether a message arrived outside the single
// conversation a Project trigger is scoped to. DMs are always in scope.
func (o *slackOrchestrator) outsideTriggerChannel(ctx context.Context, d internalslack.Decision) bool {
	if d.ChannelType == "im" {
		return false
	}
	channel := o.projectTriggerChannel(ctx)
	return channel != "" && channel != d.ChannelID
}

// replyPrivately answers a command so only its sender sees it, in the thread
// where they asked. In a DM the thread root may be the message itself, which
// Slack accepts.
func (o *slackOrchestrator) replyPrivately(ctx context.Context, d internalslack.Decision, text string) {
	threadTS := d.ThreadTS
	if d.ChannelType == "im" && threadTS == d.MessageTS {
		threadTS = "" // not in a thread: keep the reply at the DM's top level
	}
	if err := o.web.PostEphemeralInThread(ctx, d.ChannelID, d.UserID, text, threadTS); err != nil {
		log.Printf("slack connector %s: private reply to %s: %v", o.agentName, d.UserID, err)
	}
}

// conversationRun returns the run currently mapped to a message's
// conversation, or "" when there is none.
func (o *slackOrchestrator) conversationRun(ctx context.Context, d internalslack.Decision) string {
	if o.queries == nil {
		return ""
	}
	mapped, err := o.queries.GetSlackThread(ctx, sqlc.GetSlackThreadParams{
		SlackAgent: o.slackStoreKey(),
		ChannelID:  d.ChannelID,
		ThreadTs:   internalslack.ConversationThreadKey(d.ChannelType, d.ThreadTS),
	})
	if err != nil {
		return ""
	}
	return mapped.RunName
}

// conversationStatus describes the run behind a conversation for !status: its
// phase, repository, what it is doing right now, and its pull requests.
func (o *slackOrchestrator) conversationStatus(ctx context.Context, d internalslack.Decision) string {
	const none = ":information_source: No run is attached to this conversation yet. Send me a task to start one."
	runName := o.conversationRun(ctx, d)
	if runName == "" {
		return none
	}
	run := &platformv1alpha1.AgentRun{}
	if err := o.crdClient.Get(ctx, client.ObjectKey{Namespace: o.namespace, Name: runName}, run); err != nil {
		return none
	}
	phase := string(run.Status.Phase)
	var b strings.Builder
	fmt.Fprintf(&b, "%s *%s* — %s", internalslack.PhaseEmoji(phase), internalslack.PhaseLabel(phase), slackRunSummary(run))
	started := run.CreationTimestamp.Time
	if run.Status.StartedAt != nil && !run.Status.StartedAt.IsZero() {
		started = run.Status.StartedAt.Time
	}
	if !started.IsZero() {
		fmt.Fprintf(&b, "\nStarted %s ago.", time.Since(started).Round(time.Minute))
	}
	if run.Status.Phase == platformv1alpha1.AgentRunPhaseRunning {
		if steps := o.currentSteps(ctx, runName); len(steps) > 0 {
			b.WriteString("\nWorking on: " + internalslack.EscapeMrkdwn(steps[len(steps)-1].Title))
		}
	}
	monitors := &triggersv1alpha1.PullRequestMonitorList{}
	if err := o.crdClient.List(ctx, monitors, client.InNamespace(o.namespace)); err == nil {
		for _, m := range monitorsByRun(monitors.Items)[runName] {
			line := "\n• <" + m.Spec.URL + "|" + internalslack.PullRequestLabel(m.Spec.URL) + ">"
			if lifecycle := internalslack.LifecycleLabel(string(m.Status.Lifecycle)); lifecycle != "" {
				line += " — " + lifecycle
			}
			b.WriteString(line + ", " + internalslack.ChecksLabel(slackMonitorChecks(&m)))
		}
	}
	return b.String()
}

// stopConversation handles !stop: it interrupts the conversation's current
// turn exactly like Slack's native stop button, and confirms in the thread.
func (o *slackOrchestrator) stopConversation(ctx context.Context, d internalslack.Decision) {
	runName := o.conversationRun(ctx, d)
	if runName == "" {
		o.replyPrivately(ctx, d, ":information_source: Nothing is running in this conversation.")
		return
	}
	run := &platformv1alpha1.AgentRun{}
	if err := o.crdClient.Get(ctx, client.ObjectKey{Namespace: o.namespace, Name: runName}, run); err != nil ||
		run.Status.Phase != platformv1alpha1.AgentRunPhaseRunning {
		// Recording a stop with no turn in flight would interrupt the next one.
		o.replyPrivately(ctx, d, ":information_source: No turn is in progress here; nothing to stop.")
		return
	}
	if err := o.interruptRun(ctx, runName, d.UserID); err != nil {
		log.Printf("slack connector %s: !stop for %s: %v", o.agentName, runName, err)
		o.replyPrivately(ctx, d, ":warning: I couldn't stop the run. Try again, or stop it from the Home tab.")
		return
	}
	if !o.signalStop(runName) {
		// No reply watcher is waiting (e.g. the connector restarted mid-turn),
		// so nothing else will confirm the stop.
		o.replyPrivately(ctx, d, slackStoppedMessage)
	}
}

// followsThread reports whether an un-mentioned channel message is a reply in
// a thread where this agent has a conversation that is still within its idle
// window. Such replies continue the conversation without a new @mention.
func (o *slackOrchestrator) followsThread(ctx context.Context, msg internalslack.InboundMessage) bool {
	if o.queries == nil || !internalslack.IsFollowableThreadReply(msg) {
		return false
	}
	mapped, err := o.queries.GetSlackThread(ctx, sqlc.GetSlackThreadParams{
		SlackAgent: o.slackStoreKey(), ChannelID: msg.ChannelID, ThreadTs: msg.ThreadTS,
	})
	return err == nil && mapped.RunName != "" && time.Since(mapped.UpdatedAt) < o.idleWindow()
}
