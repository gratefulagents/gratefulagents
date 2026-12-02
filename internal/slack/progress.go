package slack

import (
	"context"
	"fmt"
	"strings"

	slackgo "github.com/slack-go/slack"
)

// Slack's limits for a plan block: at most 50 tasks. The connector shows far
// fewer so the card stays glanceable in a thread.
const (
	// MaxProgressSteps is how many steps a progress card renders; older steps
	// are folded into a single "earlier steps" line.
	MaxProgressSteps = 8
	// maxProgressTitleRunes bounds one step title.
	maxProgressTitleRunes = 120
)

// ProgressStatus is the state of one step on a progress card.
type ProgressStatus string

const (
	ProgressRunning  ProgressStatus = "in_progress"
	ProgressComplete ProgressStatus = "complete"
	ProgressError    ProgressStatus = "error"
)

// ProgressStep is one unit of agent work (a tool call, a sub-agent) shown on
// the progress card.
type ProgressStep struct {
	ID     string
	Title  string
	Status ProgressStatus
}

// BuildProgressBlocks renders the live progress card for a turn: one plan
// block (Slack's native agent task list) titled with the turn's state. Slack
// recommends a plan block updated through chat.update, rather than a stream,
// for work that can outlast the ten-minute stream limit. Only the newest
// MaxProgressSteps steps are listed; hidden counts the older ones.
func BuildProgressBlocks(title string, steps []ProgressStep, hidden int) []slackgo.Block {
	if len(steps) > MaxProgressSteps {
		hidden += len(steps) - MaxProgressSteps
		steps = steps[len(steps)-MaxProgressSteps:]
	}
	tasks := make([]*slackgo.TaskCardBlock, 0, len(steps)+1)
	if hidden > 0 {
		noun := "steps"
		if hidden == 1 {
			noun = "step"
		}
		tasks = append(tasks, slackgo.NewTaskCardBlock("earlier", fmt.Sprintf("%d earlier %s", hidden, noun)).
			WithStatus(slackgo.TaskCardStatusComplete))
	}
	for _, step := range steps {
		status := slackgo.TaskCardStatus(step.Status)
		if status == "" {
			status = slackgo.TaskCardStatusInProgress
		}
		tasks = append(tasks, slackgo.NewTaskCardBlock(step.ID, truncateRunes(step.Title, maxProgressTitleRunes)).
			WithStatus(status))
	}
	return []slackgo.Block{slackgo.NewPlanBlock(title).WithTasks(tasks...)}
}

// ProgressFallbackText is the notification/plain-text fallback for a progress
// card: the title and the newest step.
func ProgressFallbackText(title string, steps []ProgressStep) string {
	if len(steps) == 0 {
		return title
	}
	return title + " " + steps[len(steps)-1].Title
}

// PostEphemeralInThread posts a message only the given user can see, inside a
// thread when threadTS is set. Used for private command replies (!status,
// !help) that should not add noise to a shared thread.
func (c *Client) PostEphemeralInThread(ctx context.Context, channelID, userID, text, threadTS string) error {
	api, err := c.requireBot()
	if err != nil {
		return err
	}
	opts := []slackgo.MsgOption{slackgo.MsgOptionText(text, false)}
	if strings.TrimSpace(threadTS) != "" {
		opts = append(opts, slackgo.MsgOptionTS(threadTS))
	}
	if _, err := api.PostEphemeralContext(ctx, channelID, userID, opts...); err != nil {
		return fmt.Errorf("slack chat.postEphemeral: %w", err)
	}
	return nil
}
