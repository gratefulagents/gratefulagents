package slack

import (
	"encoding/json"
	"fmt"
	"strings"
	"testing"
)

func TestRouteThreadFollowUp(t *testing.T) {
	cfg := RouterConfig{OwnerUserID: "UOWNER", BotUserID: "UBOT", Commanders: []string{"UCMD"}}
	reply := InboundMessage{
		ChannelType: "channel", ChannelID: "C1", UserID: "UOWNER",
		Text: "also update the docs", TS: "200.000002", ThreadTS: "200.000001", FollowsThread: true,
	}

	d := Route(reply, cfg)
	if d.Kind != RouteCommand || d.ThreadTS != "200.000001" || d.Text != "also update the docs" {
		t.Fatalf("owner reply in an active thread should continue it: %+v", d)
	}

	commander := reply
	commander.UserID = "UCMD"
	commander.ChannelType = "group"
	if d := Route(commander, cfg); d.Kind != RouteCommand {
		t.Fatalf("commander reply in a private channel thread should continue it: %+v", d)
	}

	// Other participants never command the agent, and are not "declined":
	// they did not address it.
	stranger := reply
	stranger.UserID = "USTRANGER"
	if d := Route(stranger, cfg); d.Kind != RouteIgnore {
		t.Fatalf("a non-commander's reply must be ignored: %+v", d)
	}

	for name, mutate := range map[string]func(*InboundMessage){
		"no active conversation": func(m *InboundMessage) { m.FollowsThread = false },
		"aside":                  func(m *InboundMessage) { m.Text = "(aside) not for the bot" },
		"bang aside":             func(m *InboundMessage) { m.Text = "!ASIDE ignore this" },
		"top-level message":      func(m *InboundMessage) { m.ThreadTS = "" },
		"thread root itself":     func(m *InboundMessage) { m.ThreadTS = m.TS },
		"edit":                   func(m *InboundMessage) { m.SubType = "message_changed" },
		"group DM":               func(m *InboundMessage) { m.ChannelType = "mpim" },
		"bot message":            func(m *InboundMessage) { m.BotID = "B1" },
	} {
		m := reply
		mutate(&m)
		if d := Route(m, cfg); d.Kind != RouteIgnore {
			t.Errorf("%s: got %s (%s), want ignore", name, d.Kind, d.Reason)
		}
	}

	// A reply that also carries the mention is delivered twice by Slack; the
	// message-event copy strips the mention like the app_mention copy does.
	mentioned := reply
	mentioned.Text = "<@UBOT> also update the docs"
	if d := Route(mentioned, cfg); d.Text != "also update the docs" {
		t.Errorf("leading mention should be stripped, got %q", d.Text)
	}
}

func TestBuildProgressBlocks(t *testing.T) {
	steps := []ProgressStep{
		{ID: "a", Title: "Reading a file", Status: ProgressComplete},
		{ID: "b", Title: strings.Repeat("x", 500), Status: ProgressError},
		{ID: "c", Title: "Running a command"},
	}
	raw, err := json.Marshal(BuildProgressBlocks("Working on it", steps, 0))
	if err != nil {
		t.Fatal(err)
	}
	var blocks []struct {
		Type  string `json:"type"`
		Title string `json:"title"`
		Tasks []struct {
			TaskID string `json:"task_id"`
			Title  string `json:"title"`
			Status string `json:"status"`
		} `json:"tasks"`
	}
	if err := json.Unmarshal(raw, &blocks); err != nil {
		t.Fatal(err)
	}
	if len(blocks) != 1 || blocks[0].Type != "plan" || blocks[0].Title != "Working on it" {
		t.Fatalf("want a single titled plan block, got %s", raw)
	}
	tasks := blocks[0].Tasks
	if len(tasks) != 3 || tasks[0].Status != "complete" || tasks[1].Status != "error" || tasks[2].Status != "in_progress" {
		t.Fatalf("unexpected task states: %+v", tasks)
	}
	if n := len([]rune(tasks[1].Title)); n > maxProgressTitleRunes {
		t.Fatalf("title is %d runes, over the cap", n)
	}
}

func TestBuildProgressBlocksFoldsOlderSteps(t *testing.T) {
	steps := make([]ProgressStep, 0, MaxProgressSteps+3)
	for i := range MaxProgressSteps + 3 {
		steps = append(steps, ProgressStep{ID: fmt.Sprint(i), Title: fmt.Sprintf("step %d", i), Status: ProgressComplete})
	}
	raw, _ := json.Marshal(BuildProgressBlocks("Working on it", steps, 0))
	out := string(raw)
	if !strings.Contains(out, "3 earlier steps") {
		t.Fatalf("older steps should be folded into one line: %s", out)
	}
	if strings.Contains(out, `"step 2"`) || !strings.Contains(out, `"step 3"`) || !strings.Contains(out, fmt.Sprintf(`"step %d"`, MaxProgressSteps+2)) {
		t.Fatalf("only the newest steps should be listed: %s", out)
	}
	if got := strings.Count(out, `"task_id"`); got != MaxProgressSteps+1 {
		t.Fatalf("got %d tasks, want %d", got, MaxProgressSteps+1)
	}
}

func TestProgressFallbackText(t *testing.T) {
	if got := ProgressFallbackText("Working on it", nil); got != "Working on it" {
		t.Errorf("got %q", got)
	}
	if got := ProgressFallbackText("Working on it", []ProgressStep{{Title: "a"}, {Title: "b"}}); got != "Working on it b" {
		t.Errorf("got %q", got)
	}
}
