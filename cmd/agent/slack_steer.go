package main

import (
	"context"
	"errors"
	"fmt"
	"log"
	"strings"

	platformv1alpha1 "github.com/gratefulagents/gratefulagents/api/platform/v1alpha1"
	"github.com/gratefulagents/gratefulagents/internal/orchestration"
	internalslack "github.com/gratefulagents/gratefulagents/internal/slack"
	"github.com/gratefulagents/gratefulagents/internal/store"
	"github.com/gratefulagents/gratefulagents/internal/store/sessionclient"
	"k8s.io/client-go/util/retry"
	"sigs.k8s.io/controller-runtime/pkg/client"
)

// Delivery states of a queued user message, as the session store reports them.
const (
	slackDeliveryPending = "pending"
	slackDeliveryClaimed = "claimed"
)

// steeredMessage is one message folded into a running turn: the session
// message that carries it and the Slack message it came from.
type steeredMessage struct {
	id        int64
	messageTS string
}

// turnSteering delivers the messages a user sends while a turn is running.
//
// Without it a follow-up ("actually, use the staging database") waits in the
// conversation queue until the turn ends, so the agent finishes the work it
// was just told to change. Instead the message is appended to the run's
// session as an immediate message, which the runner folds into the turn in
// progress before its next model call.
//
// Not every message can be steered. One that starts a new run (!new) or picks
// a repository or branch applies to a run that does not exist yet, and a turn
// whose reply is held for approval is tied to the one request shown on the
// approval card. Those are deferred: they run as the next turn, as before.
type turnSteering struct {
	o        *slackOrchestrator
	w        replyWatch
	sent     []steeredMessage
	deferred []internalslack.Decision
	// woken records that the run was already woken for the pending steers, so
	// a run that ends again without consuming them is not woken in a loop.
	woken bool
}

func (o *slackOrchestrator) newTurnSteering(w replyWatch) *turnSteering {
	return &turnSteering{o: o, w: w}
}

// accept steers d into the running turn, or defers it to the next turn.
func (s *turnSteering) accept(ctx context.Context, d internalslack.Decision) {
	if strings.TrimSpace(d.Text) == "" && len(d.Files) == 0 {
		return
	}
	// Once a message is deferred every later one follows it, so the agent
	// never sees a conversation out of order.
	if len(s.deferred) > 0 || !s.steerable(d) {
		s.deferred = append(s.deferred, d)
		return
	}
	text, images := s.o.turnText(ctx, d, "")
	if d.UserID != "" && d.UserID != s.w.requester {
		text = "(From <@" + d.UserID + ">) " + text
	}
	id, err := s.o.appendSteer(ctx, s.w.runName, text, images)
	if err != nil {
		if !errors.Is(err, store.ErrSessionEnded) {
			log.Printf("slack connector %s: steering %s (queued for the next turn): %v", s.o.agentName, s.w.runName, err)
		}
		s.deferred = append(s.deferred, d)
		return
	}
	s.sent = append(s.sent, steeredMessage{id: id, messageTS: d.MessageTS})
	s.woken = false
	if s.o.queries != nil {
		// Extends the conversation's idle window, as a turn of its own would.
		s.o.recordConversationActivity(ctx, d, s.w.runName, slackKindCommand)
	}
	if d.MessageTS != "" {
		_ = s.o.web.AddReactionAsBot(ctx, d.ChannelID, d.MessageTS, "eyes")
	}
}

// steerable reports whether d may join the turn in progress.
func (s *turnSteering) steerable(d internalslack.Decision) bool {
	return !s.w.gate && !d.ForceNew && d.Repo == "" && d.Branch == ""
}

// outstanding reports whether steered messages are still unanswered. pending
// means the runner has not picked one up yet; a claimed message is being
// worked on. A message folded into a turn is completed together with that
// turn's reply, so either state means another reply is still to come.
func (s *turnSteering) outstanding(ctx context.Context) (pending, any bool) {
	if len(s.sent) == 0 || s.o.store == nil {
		return false, false
	}
	sess, err := s.o.store.GetSessionByRun(ctx, s.w.runName, s.o.namespace)
	if err != nil || sess == nil {
		return false, false
	}
	msgs, err := s.o.store.GetMessages(ctx, sess.ID)
	if err != nil {
		return false, false
	}
	states := make(map[int64]string, len(msgs))
	for _, m := range msgs {
		states[m.ID] = m.DeliveryState
	}
	for _, sent := range s.sent {
		switch states[sent.id] {
		case slackDeliveryPending:
			pending, any = true, true
		case slackDeliveryClaimed:
			any = true
		}
	}
	return pending, any
}

// revive wakes a run that ended (or paused) while a steered message was still
// waiting, so the message is answered instead of sitting in a queue nobody is
// reading. It reports whether the watch should keep waiting for that answer.
func (s *turnSteering) revive(ctx context.Context, run *platformv1alpha1.AgentRun) bool {
	if !isTerminalPhase(run.Status.Phase) && run.Status.Phase != platformv1alpha1.AgentRunPhasePaused {
		return false
	}
	if pending, _ := s.outstanding(ctx); !pending || s.woken {
		return false
	}
	if err := s.o.bumpWake(ctx, s.w.runName); err != nil {
		log.Printf("slack connector %s: waking %s for a steered message: %v", s.o.agentName, s.w.runName, err)
		return false
	}
	s.woken = true
	return true
}

// withdraw cancels the steered messages the runner has not picked up yet. It
// runs when the user stops the turn: without it the run would start a fresh
// turn on the queued message right after being told to stop. A message the
// runner already consumed is left alone (the stop interrupts that work).
func (s *turnSteering) withdraw(ctx context.Context) {
	if len(s.sent) == 0 || s.o.store == nil {
		return
	}
	sess, err := s.o.store.GetSessionByRun(ctx, s.w.runName, s.o.namespace)
	if err != nil || sess == nil {
		return
	}
	for _, sent := range s.sent {
		err := s.o.store.CancelUndeliveredUserMessage(ctx, sess.ID, sent.id)
		if err != nil && !errors.Is(err, store.ErrMessageDelivered) {
			log.Printf("slack connector %s: withdrawing steered message %d from %s: %v",
				s.o.agentName, sent.id, s.w.runName, err)
		}
	}
}

// resolveReactions swaps :eyes: for the outcome on every steered message.
func (s *turnSteering) resolveReactions(ctx context.Context, outcome string) {
	for _, sent := range s.sent {
		s.o.resolveTurnReaction(ctx, s.w.channelID, sent.messageTS, outcome)
	}
}

// appendSteer records text as an immediate user message on the run's session
// and returns its id. store.ErrSessionEnded means the session finished first.
func (o *slackOrchestrator) appendSteer(
	ctx context.Context, runName, text string, images []sessionclient.MessageImage,
) (int64, error) {
	if o.store == nil {
		return 0, errors.New("no session store configured")
	}
	if strings.TrimSpace(text) == "" {
		return 0, errors.New("nothing to send")
	}
	sess, err := o.store.GetSessionByRun(ctx, runName, o.namespace)
	if err != nil {
		return 0, fmt.Errorf("finding session for %s: %w", runName, err)
	}
	if sess == nil {
		return 0, fmt.Errorf("no session for %s", runName)
	}
	metadata := turnMetadata(sessionclient.UserMessageModeImmediate, images)
	var msg *store.Message
	if appender, ok := o.store.(store.ActiveUserMessageAppender); ok {
		msg, err = appender.AppendUserMessageIfActive(ctx, sess.ID, text, metadata)
	} else {
		msg, err = o.store.AppendMessage(ctx, sess.ID, "user", text, metadata)
	}
	if err != nil {
		return 0, err
	}
	if msg == nil {
		return 0, errors.New("the session store returned no message")
	}
	return msg.ID, nil
}

// wakeRun resumes a conversation's run with the next turn's message.
func (o *slackOrchestrator) wakeRun(
	ctx context.Context, runName, text string, images []sessionclient.MessageImage,
) error {
	if len(images) == 0 {
		return orchestration.WakeAgentRun(ctx, o.crdClient, o.store, o.namespace, runName, text)
	}
	return orchestration.WakeAgentRunWithMetadata(ctx, o.crdClient, o.store, o.namespace, runName, text,
		turnMetadata(sessionclient.UserMessageModeEnqueue, images))
}

// bumpWake asks the controller to provision a runner for a run whose session
// already holds the message to work on.
func (o *slackOrchestrator) bumpWake(ctx context.Context, runName string) error {
	key := client.ObjectKey{Namespace: o.namespace, Name: runName}
	return retry.RetryOnConflict(retry.DefaultRetry, func() error {
		run := &platformv1alpha1.AgentRun{}
		if err := o.crdClient.Get(ctx, key, run); err != nil {
			return err
		}
		patch := client.MergeFromWithOptions(run.DeepCopy(), client.MergeFromWithOptimisticLock{})
		run.Spec.WakeRequests++
		return o.crdClient.Patch(ctx, run, patch)
	})
}
