package provider

import (
	"context"
	"fmt"
	"net/http"
	"strings"
	"testing"
	"time"
)

func collectHardeningStreamEvents(t *testing.T, parse func(chan<- StreamEvent) error) ([]StreamEvent, error) {
	t.Helper()
	out := make(chan StreamEvent, 64)
	err := parse(out)
	close(out)
	var events []StreamEvent
	for ev := range out {
		events = append(events, ev)
	}
	return events, err
}

func TestProviderHardeningSSEBoundsLineLength(t *testing.T) {
	// A single line larger than the configured limit must fail instead of
	// allocating without bound.
	stream := "data: " + strings.Repeat("x", maxSSELineBytes+1)
	events, err := collectHardeningStreamEvents(t, func(out chan<- StreamEvent) error {
		return ParseSSEStream(context.Background(), strings.NewReader(stream), out)
	})
	if err == nil {
		t.Fatal("expected overlong-line error")
	}
	if !strings.Contains(err.Error(), "exceeds") || !strings.Contains(err.Error(), "bytes") {
		t.Fatalf("error = %v, want line-length error", err)
	}
	if len(events) != 1 || events[0].Type != EventError {
		t.Fatalf("events = %+v, want one error event", events)
	}
}

func TestProviderHardeningSSEMidStreamErrors(t *testing.T) {
	cases := []struct {
		name  string
		frame string
		want  []string
	}{
		{
			name:  "object",
			frame: `{"error":{"message":"upstream exploded","type":"server_error","code":500}}`,
			want:  []string{"upstream exploded", "server_error", "500"},
		},
		{
			name:  "string",
			frame: `{"error":"rate limited by upstream"}`,
			want:  []string{"rate limited by upstream"},
		},
		{
			name:  "detail",
			frame: `{"error":{"detail":"bad gateway"}}`,
			want:  []string{"bad gateway"},
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			stream := `data: {"choices":[{"index":0,"delta":{"content":"partial"}}]}` + "\n\n" +
				"data: " + tc.frame + "\n\n"
			events, err := collectHardeningStreamEvents(t, func(out chan<- StreamEvent) error {
				return ParseSSEStream(context.Background(), strings.NewReader(stream), out)
			})
			if err == nil {
				t.Fatal("expected mid-stream error")
			}
			for _, want := range tc.want {
				if !strings.Contains(err.Error(), want) {
					t.Fatalf("error = %v, want %q", err, want)
				}
			}
			var sawError, sawDone bool
			var content string
			for _, ev := range events {
				switch ev.Type {
				case EventTextDelta:
					content += ev.Text
				case EventError:
					sawError = true
					if ev.Err == nil {
						t.Fatal("error event has nil Err")
					}
				case EventDone:
					sawDone = true
				}
			}
			if content != "partial" {
				t.Fatalf("content = %q, want partial", content)
			}
			if !sawError {
				t.Fatal("missing error event")
			}
			if sawDone {
				t.Fatal("mid-stream error must not be reported as done")
			}
		})
	}
}

func TestProviderHardeningSSEToolCallIndexes(t *testing.T) {
	cases := []struct {
		name  string
		index int
	}{
		{name: "negative", index: -1},
		{name: "huge", index: maxToolCallIndex},
		{name: "absurd", index: 1 << 30},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			stream := fmt.Sprintf(`data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":%d,"id":"call","type":"function","function":{"name":"f","arguments":"{}"}}]}}]}`+"\n\n", tc.index)
			events, err := collectHardeningStreamEvents(t, func(out chan<- StreamEvent) error {
				return ParseSSEStream(context.Background(), strings.NewReader(stream), out)
			})
			if err == nil {
				t.Fatal("expected invalid tool-call index error")
			}
			if !strings.Contains(err.Error(), "invalid tool call index") {
				t.Fatalf("error = %v", err)
			}
			for _, ev := range events {
				if ev.Type == EventToolCallDelta {
					t.Fatalf("invalid tool-call delta was emitted: %+v", ev)
				}
			}
		})
	}

	// Boundary: the last valid index must still be accepted.
	stream := fmt.Sprintf(`data: {"choices":[{"index":0,"delta":{"tool_calls":[{"index":%d,"function":{"arguments":"{}"}}]}}]}`+"\n\n"+"data: [DONE]\n\n", maxToolCallIndex-1)
	events, err := collectHardeningStreamEvents(t, func(out chan<- StreamEvent) error {
		return ParseSSEStream(context.Background(), strings.NewReader(stream), out)
	})
	if err != nil {
		t.Fatalf("last valid index rejected: %v", err)
	}
	var sawTool, sawDone bool
	for _, ev := range events {
		if ev.Type == EventToolCallDelta && ev.ToolCallIndex == maxToolCallIndex-1 {
			sawTool = true
		}
		if ev.Type == EventDone {
			sawDone = true
		}
	}
	if !sawTool || !sawDone {
		t.Fatalf("events = %+v, want tool delta and done", events)
	}
}

func TestProviderHardeningParseRetryAfter(t *testing.T) {
	now := time.Date(2025, 1, 1, 12, 0, 0, 0, time.UTC)
	cases := []struct {
		name  string
		value string
		want  time.Duration
	}{
		{name: "empty", value: "", want: 0},
		{name: "seconds", value: "5", want: 5 * time.Second},
		{name: "zero", value: "0", want: 0},
		{name: "negative", value: "-5", want: 0},
		{name: "invalid", value: "soon", want: 0},
		{name: "just over cap", value: fmt.Sprintf("%d", int64(maxRetryAfter/time.Second)+1), want: maxRetryAfter},
		{name: "large but fits int64", value: "10000000000", want: maxRetryAfter},
		{name: "overflows int64", value: strings.Repeat("9", 100), want: maxRetryAfter},
		{name: "far future date", value: now.Add(365 * 24 * time.Hour).Format(http.TimeFormat), want: maxRetryAfter},
		{name: "past date", value: now.Add(-24 * time.Hour).Format(http.TimeFormat), want: 0},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got := parseRetryAfter(tc.value, now)
			if got != tc.want {
				t.Fatalf("parseRetryAfter(%q) = %v, want %v", tc.value, got, tc.want)
			}
			if got < 0 || got > maxRetryAfter {
				t.Fatalf("parseRetryAfter(%q) = %v, outside [0, %v]", tc.value, got, maxRetryAfter)
			}
		})
	}
}

func TestProviderHardeningResponseHeaderTimeout(t *testing.T) {
	for _, client := range []*http.Client{defaultProviderHTTPClient, newProviderHTTPClient(12 * time.Second)} {
		transport, ok := client.Transport.(*http.Transport)
		if !ok {
			t.Fatalf("transport = %T", client.Transport)
		}
		if transport.ResponseHeaderTimeout <= 0 {
			t.Fatal("ResponseHeaderTimeout must be set")
		}
	}
}
