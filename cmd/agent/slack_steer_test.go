package main

import (
	"context"
	"encoding/base64"
	"encoding/json"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/google/uuid"
	platformv1alpha1 "github.com/gratefulagents/gratefulagents/api/platform/v1alpha1"
	internalslack "github.com/gratefulagents/gratefulagents/internal/slack"
	"github.com/gratefulagents/gratefulagents/internal/store"
	"github.com/gratefulagents/gratefulagents/internal/store/sessionclient"
	"k8s.io/apimachinery/pkg/runtime"
	"sigs.k8s.io/controller-runtime/pkg/client"
	"sigs.k8s.io/controller-runtime/pkg/client/fake"
)

// steerStore is a session store that records appended user messages and lets
// a test play the runner: consuming a message and writing the turn's reply.
type steerStore struct {
	store.StateStore
	mu        sync.Mutex
	session   *store.Session
	messages  []store.Message
	cancelled []int64
	ended     bool
}

func newSteerStore() *steerStore {
	return &steerStore{session: &store.Session{ID: uuid.New()}}
}

func (s *steerStore) GetSessionByRun(context.Context, string, string) (*store.Session, error) {
	return s.session, nil
}

func (s *steerStore) GetMessages(context.Context, uuid.UUID) ([]store.Message, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return append([]store.Message(nil), s.messages...), nil
}

func (s *steerStore) AppendUserMessageIfActive(
	_ context.Context, _ uuid.UUID, content string, metadata json.RawMessage,
) (*store.Message, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if s.ended {
		return nil, store.ErrSessionEnded
	}
	msg := store.Message{
		ID: int64(len(s.messages) + 1), Role: "user", Content: content,
		Metadata: metadata, DeliveryState: slackDeliveryPending,
	}
	s.messages = append(s.messages, msg)
	return &msg, nil
}

func (s *steerStore) CancelUndeliveredUserMessage(_ context.Context, _ uuid.UUID, id int64) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	for i := range s.messages {
		if s.messages[i].ID != id {
			continue
		}
		if s.messages[i].DeliveryState != slackDeliveryPending {
			return store.ErrMessageDelivered
		}
		s.messages = append(s.messages[:i], s.messages[i+1:]...)
		s.cancelled = append(s.cancelled, id)
		return nil
	}
	return nil
}

func (s *steerStore) GetActivityEventsSince(context.Context, uuid.UUID, int64) ([]store.ActivityEvent, error) {
	return nil, nil
}

func (s *steerStore) GetRecentActivity(context.Context, uuid.UUID, int32) ([]store.ActivityEvent, error) {
	return nil, nil
}

// setState plays the runner claiming or completing a user message.
func (s *steerStore) setState(id int64, state string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	for i := range s.messages {
		if s.messages[i].ID == id {
			s.messages[i].DeliveryState = state
		}
	}
}

// reply plays the runner finishing a turn: every claimed or pending user
// message is completed and the assistant's reply is appended.
func (s *steerStore) reply(text string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	for i := range s.messages {
		if s.messages[i].Role == "user" {
			s.messages[i].DeliveryState = "completed"
		}
	}
	s.messages = append(s.messages, store.Message{
		ID: int64(len(s.messages) + 1), Role: roleAssistant, Content: text, DeliveryState: "completed",
	})
}

func (s *steerStore) userMessages() []store.Message {
	s.mu.Lock()
	defer s.mu.Unlock()
	var out []store.Message
	for _, m := range s.messages {
		if m.Role == "user" {
			out = append(out, m)
		}
	}
	return out
}

func steerOrchestrator(
	t *testing.T, phase platformv1alpha1.AgentRunPhase,
) (*slackOrchestrator, *steerStore, *fakeSlackAPI) {
	t.Helper()
	scheme := runtime.NewScheme()
	if err := platformv1alpha1.AddToScheme(scheme); err != nil {
		t.Fatalf("AddToScheme: %v", err)
	}
	run := &platformv1alpha1.AgentRun{}
	run.Name = "run-1"
	run.Namespace = "ns"
	run.Status.Phase = phase
	c := fake.NewClientBuilder().WithScheme(scheme).WithObjects(run).WithStatusSubresource(run).Build()
	f, web := newFakeSlackAPI(t)
	st := newSteerStore()
	return &slackOrchestrator{web: web, crdClient: c, store: st, namespace: "ns", agentName: "me"}, st, f
}

func steerDecision(text, ts string) internalslack.Decision {
	return internalslack.Decision{
		ChannelID: "D1", ChannelType: "im", ThreadTS: "1.1", MessageTS: ts, UserID: "U1", Text: text,
	}
}

func TestTurnSteeringDeliversImmediateMessage(t *testing.T) {
	o, st, f := steerOrchestrator(t, platformv1alpha1.AgentRunPhaseRunning)
	steer := o.newTurnSteering(replyWatch{runName: "run-1", channelID: "D1", threadTS: "1.1", requester: "U1"})

	steer.accept(context.Background(), steerDecision("use the staging database", "2.0"))

	msgs := st.userMessages()
	if len(msgs) != 1 || msgs[0].Content != "use the staging database" {
		t.Fatalf("session messages = %+v, want the steered message", msgs)
	}
	var meta struct {
		Mode string `json:"mode"`
	}
	err := json.Unmarshal(msgs[0].Metadata, &meta)
	if err != nil || meta.Mode != string(sessionclient.UserMessageModeImmediate) {
		t.Fatalf("metadata = %s (err %v), want immediate mode so the runner folds it into the turn", msgs[0].Metadata, err)
	}
	if len(steer.deferred) != 0 {
		t.Fatalf("deferred = %+v, want none", steer.deferred)
	}
	if got := strings.Join(f.methods(), ","); !strings.Contains(got, "reactions.add") {
		t.Errorf("calls %q: the steered message was not acknowledged with a reaction", got)
	}
	if pending, unanswered := steer.outstanding(context.Background()); !pending || !unanswered {
		t.Errorf("outstanding = %v, %v; want a pending, unanswered message", pending, unanswered)
	}
	st.setState(msgs[0].ID, slackDeliveryClaimed)
	if pending, unanswered := steer.outstanding(context.Background()); pending || !unanswered {
		t.Errorf("outstanding after claim = %v, %v; want claimed (not pending) but still unanswered", pending, unanswered)
	}
	st.reply("done")
	if _, unanswered := steer.outstanding(context.Background()); unanswered {
		t.Error("outstanding after the reply: want the steered message answered")
	}
}

func TestTurnSteeringAttributesOtherSenders(t *testing.T) {
	o, st, _ := steerOrchestrator(t, platformv1alpha1.AgentRunPhaseRunning)
	steer := o.newTurnSteering(replyWatch{runName: "run-1", channelID: "D1", threadTS: "1.1", requester: "U1"})
	d := steerDecision("also update the docs", "2.0")
	d.UserID = "U2"

	steer.accept(context.Background(), d)

	msgs := st.userMessages()
	if len(msgs) != 1 || msgs[0].Content != "(From <@U2>) also update the docs" {
		t.Fatalf("session messages = %+v, want the sender named", msgs)
	}
}

func TestTurnSteeringDefersWhatCannotJoinTheTurn(t *testing.T) {
	cases := []struct {
		name   string
		gate   bool
		ended  bool
		mutate func(*internalslack.Decision)
	}{
		{name: "new run", mutate: func(d *internalslack.Decision) { d.ForceNew = true }},
		{name: "repository option", mutate: func(d *internalslack.Decision) { d.Repo = "org/repo" }},
		{name: "branch option", mutate: func(d *internalslack.Decision) { d.Branch = "main" }},
		{name: "reply held for approval", gate: true},
		{name: "session already ended", ended: true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			o, st, _ := steerOrchestrator(t, platformv1alpha1.AgentRunPhaseRunning)
			st.ended = tc.ended
			steer := o.newTurnSteering(replyWatch{runName: "run-1", channelID: "D1", threadTS: "1.1", gate: tc.gate})
			first := steerDecision("first", "2.0")
			if tc.mutate != nil {
				tc.mutate(&first)
			}
			steer.accept(context.Background(), first)
			// A later plain message must not overtake the deferred one.
			steer.accept(context.Background(), steerDecision("second", "3.0"))

			if msgs := st.userMessages(); len(msgs) != 0 {
				t.Fatalf("session messages = %+v, want nothing steered", msgs)
			}
			if len(steer.deferred) != 2 || steer.deferred[0].Text != "first" || steer.deferred[1].Text != "second" {
				t.Fatalf("deferred = %+v, want both messages in order", steer.deferred)
			}
		})
	}
}

func TestTurnSteeringWithdrawsUnconsumedMessagesOnStop(t *testing.T) {
	o, st, _ := steerOrchestrator(t, platformv1alpha1.AgentRunPhaseRunning)
	steer := o.newTurnSteering(replyWatch{runName: "run-1", channelID: "D1", threadTS: "1.1"})
	steer.accept(context.Background(), steerDecision("consumed", "2.0"))
	steer.accept(context.Background(), steerDecision("still queued", "3.0"))
	st.setState(steer.sent[0].id, slackDeliveryClaimed)

	steer.withdraw(context.Background())

	if len(st.cancelled) != 1 || st.cancelled[0] != steer.sent[1].id {
		t.Fatalf("cancelled = %v, want only the queued message %d", st.cancelled, steer.sent[1].id)
	}
}

func TestTurnSteeringRevivesEndedRunOnce(t *testing.T) {
	o, _, _ := steerOrchestrator(t, platformv1alpha1.AgentRunPhaseSucceeded)
	ctx := context.Background()
	steer := o.newTurnSteering(replyWatch{runName: "run-1", channelID: "D1", threadTS: "1.1"})
	key := client.ObjectKey{Namespace: "ns", Name: "run-1"}
	run := &platformv1alpha1.AgentRun{}
	if err := o.crdClient.Get(ctx, key, run); err != nil {
		t.Fatal(err)
	}

	if steer.revive(ctx, run) {
		t.Fatal("revive with nothing steered: want false")
	}
	steer.accept(ctx, steerDecision("one more thing", "2.0"))
	if !steer.revive(ctx, run) {
		t.Fatal("revive with a queued steer on an ended run: want true")
	}
	if steer.revive(ctx, run) {
		t.Fatal("second revive for the same message: want false, the run was already woken")
	}
	if err := o.crdClient.Get(ctx, key, run); err != nil {
		t.Fatal(err)
	}
	if run.Spec.WakeRequests != 1 {
		t.Fatalf("WakeRequests = %d, want exactly one wake", run.Spec.WakeRequests)
	}

	running := run.DeepCopy()
	running.Status.Phase = platformv1alpha1.AgentRunPhaseRunning
	other := o.newTurnSteering(replyWatch{runName: "run-1", channelID: "D1", threadTS: "1.1"})
	other.accept(ctx, steerDecision("while running", "3.0"))
	if other.revive(ctx, running) {
		t.Fatal("revive on a running run: want false, its runner reads the queue itself")
	}
}

// A message sent while the turn is running reaches the session before the
// turn's reply, and the watch ends once that reply has answered it.
func TestStreamRepliesSteersMessagesSentDuringTheTurn(t *testing.T) {
	o, st, f := steerOrchestrator(t, platformv1alpha1.AgentRunPhaseRunning)
	inbox := make(chan internalslack.Decision, 2)
	inbox <- steerDecision("use the staging database", "2.0")
	deferred := steerDecision("start over", "3.0")
	deferred.ForceNew = true
	inbox <- deferred

	result := make(chan []internalslack.Decision, 1)
	go func() {
		result <- o.streamReplies(context.Background(), replyWatch{
			runName: "run-1", channelID: "D1", threadTS: "1.1", messageTS: "1.0", channelType: "im", inbox: inbox,
		})
	}()

	deadline := time.Now().Add(5 * time.Second)
	for len(st.userMessages()) == 0 {
		if time.Now().After(deadline) {
			t.Fatal("the message sent during the turn never reached the session")
		}
		time.Sleep(10 * time.Millisecond)
	}
	st.reply("Switched to staging.")

	select {
	case left := <-result:
		if len(left) != 1 || left[0].Text != "start over" {
			t.Fatalf("returned %+v, want the !new message handed back for the next turn", left)
		}
	case <-time.After(15 * time.Second):
		t.Fatal("watcher did not finish after the reply")
	}
	got := strings.Join(f.methods(), ",")
	if !strings.Contains(got, "chat.startStream") && !strings.Contains(got, "chat.postMessage") {
		t.Errorf("calls %q: the reply was not delivered", got)
	}
}

// pngBytes is a minimal valid PNG header, enough for content sniffing.
var pngBytes = []byte("\x89PNG\r\n\x1a\n\x00\x00\x00\rIHDR\x00\x00\x00\x01\x00\x00\x00\x01\x08\x06\x00\x00\x00")

func imageOrchestrator(t *testing.T) (*slackOrchestrator, string) {
	t.Helper()
	mux := http.NewServeMux()
	mux.HandleFunc("/files/shot.png", func(w http.ResponseWriter, _ *http.Request) { _, _ = w.Write(pngBytes) })
	mux.HandleFunc("/files/login.png", func(w http.ResponseWriter, _ *http.Request) {
		_, _ = w.Write([]byte("<!DOCTYPE html><html><body>Sign in to Slack</body></html>"))
	})
	mux.HandleFunc("/files/missing.png", func(w http.ResponseWriter, _ *http.Request) {
		w.WriteHeader(http.StatusNotFound)
	})
	srv := httptest.NewServer(mux)
	t.Cleanup(srv.Close)
	web, err := internalslack.New(internalslack.Tokens{BotToken: "xoxb-test"},
		internalslack.WithAPIURL(srv.URL+"/api/"), internalslack.WithHTTPClient(srv.Client()))
	if err != nil {
		t.Fatalf("New: %v", err)
	}
	return &slackOrchestrator{web: web, agentName: "me"}, srv.URL
}

func TestDescribeFilesAttachesImages(t *testing.T) {
	o, base := imageOrchestrator(t)
	text, images := o.describeFiles(context.Background(), []internalslack.File{
		{ID: "F1", Name: "shot.png", Mimetype: "image/png", Size: len(pngBytes), URLPrivate: base + "/files/shot.png"},
	})

	if len(images) != 1 {
		t.Fatalf("images = %d, want the screenshot attached (text: %s)", len(images), text)
	}
	if images[0].MediaType != "image/png" || images[0].Data != base64.StdEncoding.EncodeToString(pngBytes) {
		t.Errorf("image = %s / %d bytes of base64, want the PNG bytes", images[0].MediaType, len(images[0].Data))
	}
	if !strings.Contains(text, `"shot.png"`) || !strings.Contains(text, "included with this message") {
		t.Errorf("text = %q, want the image announced as attached", text)
	}
	if strings.Contains(text, "not visible") {
		t.Errorf("text = %q: an attached image must not be called invisible", text)
	}
}

func TestDescribeFilesExplainsImagesItCannotAttach(t *testing.T) {
	o, base := imageOrchestrator(t)
	cases := []struct {
		name string
		file internalslack.File
		want string
	}{
		{
			name: "too large",
			file: internalslack.File{
				Name: "big.png", Mimetype: "image/png", Size: slackMaxImageBytes + 1, URLPrivate: base + "/files/shot.png",
			},
			want: "larger than",
		},
		{
			name: "no download link",
			file: internalslack.File{Name: "ext.png", Mimetype: "image/png", Size: 10},
			want: "did not provide a download link",
		},
		{
			name: "download fails",
			file: internalslack.File{Name: "gone.png", Mimetype: "image/png", Size: 10, URLPrivate: base + "/files/missing.png"},
			want: "could not be downloaded",
		},
		{
			// A token without files:read gets Slack's sign-in page, not the image.
			name: "not actually an image",
			file: internalslack.File{Name: "login.png", Mimetype: "image/png", Size: 10, URLPrivate: base + "/files/login.png"},
			want: "unsupported image format",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			text, images := o.describeFiles(context.Background(), []internalslack.File{tc.file})
			if len(images) != 0 {
				t.Fatalf("images = %d, want none", len(images))
			}
			if !strings.Contains(text, "not visible to you") || !strings.Contains(text, tc.want) {
				t.Errorf("text = %q, want it to say the image is not visible because %q", text, tc.want)
			}
		})
	}
}

func TestDescribeFilesCapsImagesPerMessage(t *testing.T) {
	o, base := imageOrchestrator(t)
	files := make([]internalslack.File, 0, slackMaxImages+1)
	for range slackMaxImages + 1 {
		files = append(files, internalslack.File{
			Name: "shot.png", Mimetype: "image/png", Size: len(pngBytes), URLPrivate: base + "/files/shot.png",
		})
	}
	text, images := o.describeFiles(context.Background(), files)
	if len(images) != slackMaxImages {
		t.Fatalf("images = %d, want the cap of %d", len(images), slackMaxImages)
	}
	if !strings.Contains(text, "only the first") {
		t.Errorf("text = %q, want the agent told an image was left out", text)
	}
}

func TestTurnMetadataCarriesImagesOnly(t *testing.T) {
	if got := turnMetadata(sessionclient.UserMessageModeEnqueue, nil); got != nil {
		t.Fatalf("metadata without images = %s, want nil so plain messages are stored as before", got)
	}
	got := turnMetadata(sessionclient.UserMessageModeEnqueue,
		[]sessionclient.MessageImage{{MediaType: "image/png", Data: "AAAA"}})
	var meta struct {
		Images []sessionclient.MessageImage `json:"images"`
	}
	if err := json.Unmarshal(got, &meta); err != nil || len(meta.Images) != 1 || meta.Images[0].Data != "AAAA" {
		t.Fatalf("metadata = %s (err %v), want the image encoded for the session", got, err)
	}
}
