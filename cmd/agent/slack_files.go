package main

import (
	"context"
	"encoding/base64"
	"fmt"
	"log"
	"net/http"
	"strings"
	"unicode/utf8"

	internalslack "github.com/gratefulagents/gratefulagents/internal/slack"
	"github.com/gratefulagents/gratefulagents/internal/store/sessionclient"
)

// Limits for inbound attachment ingestion. Small text files are inlined into
// the turn's context; everything else is described by name/type so the agent
// knows it exists even when the content is not readable.
const (
	slackMaxInlineFiles    = 3
	slackMaxInlineBytes    = 64 * 1024 // per file cap actually inlined
	slackMaxDownloadBytes  = 256 * 1024
	slackInlineTruncNotice = "\n… (truncated)"

	// Images ride along with the turn as attachments the model can see. The
	// caps keep one message from flooding the model's context or the session
	// store; anything over them is described instead of attached.
	slackMaxImages     = 4
	slackMaxImageBytes = 5 * 1024 * 1024
)

// describeFiles renders a message's attachments for the agent. Small text-like
// files are downloaded and inlined verbatim; images are downloaded and handed
// to the agent as image attachments, so it sees them as the user does; other
// binaries are described by name. Returns "" and nil without attachments.
func (o *slackOrchestrator) describeFiles(
	ctx context.Context, files []internalslack.File,
) (string, []sessionclient.MessageImage) {
	if len(files) == 0 {
		return "", nil
	}
	var b strings.Builder
	var images []sessionclient.MessageImage
	inlined := 0
	for _, f := range files {
		name := f.Name
		if name == "" {
			name = f.ID
		}
		switch {
		case isTextualSlackFile(f) && inlined < slackMaxInlineFiles:
			content, err := o.downloadTextFile(ctx, f)
			if err != nil {
				log.Printf("slack connector %s: downloading %s: %v", o.agentName, name, err)
				fmt.Fprintf(&b, "Attached file %q (%s, %s) — could not be read.\n", name, f.Mimetype, humanSize(f.Size))
				continue
			}
			inlined++
			fmt.Fprintf(&b, "Attached file %q (%s):\n```\n%s\n```\n", name, f.Mimetype, content)
		case strings.HasPrefix(f.Mimetype, "image/"):
			image, reason := o.attachImage(ctx, f, len(images))
			if reason != "" {
				fmt.Fprintf(&b, "Attached image %q (%s, %s) — not visible to you (%s); ask the user to describe it if needed.\n",
					name, f.Mimetype, humanSize(f.Size), reason)
				continue
			}
			images = append(images, image)
			fmt.Fprintf(&b, "Attached image %q (%s, %s) — included with this message as image %d.\n",
				name, image.MediaType, humanSize(f.Size), len(images))
		default:
			fmt.Fprintf(&b, "Attached file %q (%s, %s) — content not ingested.\n", name, f.Mimetype, humanSize(f.Size))
		}
	}
	return strings.TrimSpace(b.String()), images
}

// attachImage downloads an image attachment for the model. It returns a short
// reason instead when the image cannot be attached, which the agent is told so
// it can ask rather than guess. attached is how many images the turn already
// carries.
func (o *slackOrchestrator) attachImage(
	ctx context.Context, f internalslack.File, attached int,
) (sessionclient.MessageImage, string) {
	switch {
	case attached >= slackMaxImages:
		return sessionclient.MessageImage{}, fmt.Sprintf("only the first %d images of a message are attached", slackMaxImages)
	case f.URLPrivate == "":
		return sessionclient.MessageImage{}, "Slack did not provide a download link"
	case f.Size > slackMaxImageBytes:
		return sessionclient.MessageImage{}, "larger than the " + humanSize(slackMaxImageBytes) + " limit"
	}
	// One byte over the cap makes an understated size detectable.
	data, err := o.web.DownloadFile(ctx, f.URLPrivate, slackMaxImageBytes+1)
	if err != nil {
		log.Printf("slack connector %s: downloading image %s: %v", o.agentName, f.ID, err)
		return sessionclient.MessageImage{}, "it could not be downloaded"
	}
	if len(data) > slackMaxImageBytes {
		return sessionclient.MessageImage{}, "larger than the " + humanSize(slackMaxImageBytes) + " limit"
	}
	// Trust the bytes, not Slack's label: a mislabelled or unsupported format
	// would be rejected by the model and fail the whole turn.
	mediaType := http.DetectContentType(data)
	switch mediaType {
	case "image/png", "image/jpeg", "image/gif", "image/webp":
	default:
		return sessionclient.MessageImage{}, "unsupported image format"
	}
	return sessionclient.MessageImage{
		MediaType: mediaType,
		Data:      base64.StdEncoding.EncodeToString(data),
	}, ""
}

// downloadTextFile fetches a text-like attachment and returns printable,
// size-capped content.
func (o *slackOrchestrator) downloadTextFile(ctx context.Context, f internalslack.File) (string, error) {
	data, err := o.web.DownloadFile(ctx, f.URLPrivate, slackMaxDownloadBytes)
	if err != nil {
		return "", err
	}
	if !utf8.Valid(data) {
		return "", fmt.Errorf("file %s is not valid UTF-8 text", f.Name)
	}
	return truncateUTF8(string(data), slackMaxInlineBytes, slackInlineTruncNotice), nil
}

func truncateUTF8(s string, maxBytes int, suffix string) string {
	if maxBytes < 0 || len(s) <= maxBytes {
		return s
	}
	cut := maxBytes
	for cut > 0 && !utf8.RuneStart(s[cut]) {
		cut--
	}
	return s[:cut] + suffix
}

// isTextualSlackFile reports whether an attachment looks like readable text the
// agent can ingest (source code, logs, config, plain text).
func isTextualSlackFile(f internalslack.File) bool {
	if f.URLPrivate == "" || f.Size <= 0 || f.Size > slackMaxDownloadBytes {
		return false
	}
	if strings.HasPrefix(f.Mimetype, "text/") {
		return true
	}
	switch f.Mimetype {
	case "application/json", "application/xml", "application/x-yaml", "application/javascript", "application/x-sh":
		return true
	}
	// Slack tags snippets/code by filetype even when mimetype is generic.
	switch strings.ToLower(f.Filetype) {
	case "text", "go", "python", "javascript", "typescript", "java", "c", "cpp", "csharp",
		"ruby", "rust", "php", "shell", "yaml", "json", "xml", "html", "css", "sql",
		"markdown", "diff", "patch", "log", "csv", "toml", "makefile", "dockerfile":
		return true
	}
	return false
}

// humanSize renders a byte count compactly (e.g. "12 KB").
func humanSize(n int) string {
	switch {
	case n >= 1<<20:
		return fmt.Sprintf("%.1f MB", float64(n)/(1<<20))
	case n >= 1<<10:
		return fmt.Sprintf("%d KB", n/(1<<10))
	default:
		return fmt.Sprintf("%d B", n)
	}
}
