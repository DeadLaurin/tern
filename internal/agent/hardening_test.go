package agent

import (
	"context"
	"errors"
	"fmt"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/tern-agent/tern/internal/checkpoint"
	"github.com/tern-agent/tern/internal/config"
	"github.com/tern-agent/tern/internal/permission"
	"github.com/tern-agent/tern/internal/provider"
	"github.com/tern-agent/tern/internal/tools"
)

func waitClosed(t *testing.T, ch <-chan struct{}, what string) {
	t.Helper()
	select {
	case <-ch:
	case <-time.After(5 * time.Second):
		t.Fatalf("timed out waiting for %s", what)
	}
}

func TestConcurrentConfigAndContextAccessDuringApproval(t *testing.T) {
	workDir := t.TempDir()
	p := provider.NewMockProvider()
	p.QueueSSE(sseFixture(t, "", []sseCall{
		{id: "call_bash", name: tools.ToolBash, args: `{"command":"touch marker"}`},
	}, &provider.Usage{PromptTokens: 10, CompletionTokens: 1, TotalTokens: 11}))
	p.QueueSSE(sseFixture(t, "done", nil, nil))

	approvalStarted := make(chan struct{})
	releaseApproval := make(chan struct{})
	var once sync.Once
	a := New(Options{
		Config:      testConfig(),
		Provider:    p,
		Registry:    newRegistry(t),
		Permissions: permission.New(permission.Policy{Mode: permission.ModeAsk, WorkDir: workDir}),
		WorkDir:     workDir,
		OnApprove: func(context.Context, ApprovalRequest) (bool, error) {
			once.Do(func() { close(approvalStarted) })
			<-releaseApproval
			return true, nil
		},
	})

	done := make(chan error, 1)
	go func() {
		_, err := a.RunTurn(context.Background(), "run a command", nil)
		done <- err
	}()
	waitClosed(t, approvalStarted, "approval")

	// Every one of these must return without waiting for the blocked turn.
	var wg sync.WaitGroup
	for i := 0; i < 32; i++ {
		wg.Add(1)
		go func(i int) {
			defer wg.Done()
			a.SetModel("deepseek-v4-pro")
			a.SetReasoningEffort(fmt.Sprintf("effort-%d", i))
			a.SetPermission(permission.New(permission.Policy{Mode: permission.ModeYolo, WorkDir: workDir}))
			_ = a.Model()
			_ = a.ReasoningEffort()
			_ = a.ContextTokens()
			_, _ = a.TotalUsage()
			_ = a.IsRunning()
			_ = a.InTurn()
			_ = a.History()
		}(i)
	}
	allDone := make(chan struct{})
	go func() { wg.Wait(); close(allDone) }()
	waitClosed(t, allDone, "concurrent accessors")

	close(releaseApproval)
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("RunTurn: %v", err)
		}
	case <-time.After(10 * time.Second):
		t.Fatal("RunTurn deadlocked after approval")
	}
}

func TestBashKillIsNotTreatedAsReadOnlyInPlanMode(t *testing.T) {
	workDir := t.TempDir()
	p := provider.NewMockProvider()
	p.QueueSSE(sseFixture(t, "", []sseCall{
		{id: "call_kill", name: tools.ToolBash, args: `{"action":"kill","job_id":"job-1","command":"ls"}`},
	}, &provider.Usage{PromptTokens: 10, CompletionTokens: 1, TotalTokens: 11}))
	p.QueueSSE(sseFixture(t, "finished", nil, nil))

	approvals := 0
	a := New(Options{
		Config:      testConfig(),
		Provider:    p,
		Registry:    newRegistry(t),
		Permissions: permission.New(permission.Policy{Mode: permission.ModePlan, WorkDir: workDir}),
		WorkDir:     workDir,
		OnApprove: func(context.Context, ApprovalRequest) (bool, error) {
			approvals++
			return true, nil
		},
	})
	res, err := a.RunTurn(context.Background(), "kill the job", nil)
	if err != nil {
		t.Fatalf("RunTurn: %v", err)
	}
	if res.StopReason != StopComplete {
		t.Fatalf("stop reason = %q", res.StopReason)
	}
	if approvals != 0 {
		t.Fatalf("plan mode prompted for a kill: %d approvals", approvals)
	}
	msg, ok := findToolMessage(a.History(), "permission denied")
	if !ok || !strings.Contains(msg.Content, "plan mode") {
		t.Fatalf("kill was not denied by plan mode: %+v", a.History())
	}
}

func TestSteerMidApprovalDoesNotPromptForRemainingTools(t *testing.T) {
	workDir := t.TempDir()
	writeFile(t, workDir, "a.txt", "a\n")
	writeFile(t, workDir, "b.txt", "b\n")

	p := provider.NewMockProvider()
	p.QueueSSE(sseFixture(t, "", []sseCall{
		{id: "call_a", name: tools.ToolWrite, args: `{"path":"a.txt","content":"changed a"}`},
		{id: "call_b", name: tools.ToolWrite, args: `{"path":"b.txt","content":"changed b"}`},
	}, &provider.Usage{PromptTokens: 10, CompletionTokens: 1, TotalTokens: 11}))
	p.QueueSSE(sseFixture(t, "pivoted", nil, nil))

	var a *Agent
	approvals := 0
	a = New(Options{
		Config:      testConfig(),
		Provider:    p,
		Registry:    newRegistry(t),
		Permissions: permission.New(permission.Policy{Mode: permission.ModeAsk, WorkDir: workDir}),
		WorkDir:     workDir,
		OnApprove: func(context.Context, ApprovalRequest) (bool, error) {
			approvals++
			if approvals == 1 {
				a.Steer("stop here and pivot")
			}
			return true, nil
		},
	})
	res, err := a.RunTurn(context.Background(), "write both", nil)
	if err != nil {
		t.Fatalf("RunTurn: %v", err)
	}
	if res.StopReason != StopComplete {
		t.Fatalf("stop reason = %q", res.StopReason)
	}
	if approvals != 1 {
		t.Fatalf("approval prompts = %d, want 1 (no ghost approvals)", approvals)
	}
	if got := readFile(t, workDir+"/a.txt"); got != "a\n" {
		t.Fatalf("first tool ran despite steer: %q", got)
	}
	if got := readFile(t, workDir+"/b.txt"); got != "b\n" {
		t.Fatalf("second tool ran despite steer: %q", got)
	}
}

type steerThenErrorProvider struct {
	agent   *Agent
	err     error
	started chan struct{}
	calls   int
}

func (p *steerThenErrorProvider) ModelInfo(model string) provider.ModelCapabilities {
	return provider.DefaultModelCapabilities(model)
}

func (p *steerThenErrorProvider) Stream(context.Context, provider.ChatRequest) (<-chan provider.StreamEvent, error) {
	p.calls++
	if p.calls > 1 {
		return nil, errors.New("unexpected extra stream")
	}
	out := make(chan provider.StreamEvent, 2)
	go func() {
		defer close(out)
		if p.agent != nil {
			p.agent.Steer("queued while failing")
		}
		if p.started != nil {
			close(p.started)
		}
		out <- provider.StreamEvent{Type: provider.EventError, Err: p.err}
	}()
	return out, nil
}

func TestProviderErrorIsNotSwallowedByPendingSteer(t *testing.T) {
	workDir := t.TempDir()
	providerErr := errors.New("provider: HTTP 401 unauthorized")
	p := &steerThenErrorProvider{err: providerErr, started: make(chan struct{})}
	a := New(Options{
		Config:      testConfig(),
		Provider:    p,
		Registry:    newRegistry(t),
		Permissions: yoloPermissions(workDir),
		WorkDir:     workDir,
	})
	p.agent = a

	res, err := a.RunTurn(context.Background(), "go", nil)
	waitClosed(t, p.started, "provider error")
	if !errors.Is(err, providerErr) {
		t.Fatalf("err = %v, want the provider error", err)
	}
	if res == nil || res.StopReason != StopError {
		t.Fatalf("result = %+v, want StopError", res)
	}
	if got := a.PendingSteers(); got != 0 {
		t.Fatalf("leftover steers after failed turn = %d, want 0", got)
	}
}

func TestParentCancelDuringStreamReturnsCancelled(t *testing.T) {
	workDir := t.TempDir()
	p := &blockingStreamProvider{started: make(chan struct{})}
	a := New(Options{
		Config:      testConfig(),
		Provider:    p,
		Registry:    newRegistry(t),
		Permissions: yoloPermissions(workDir),
		WorkDir:     workDir,
	})
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan *TurnResult, 1)
	errCh := make(chan error, 1)
	go func() {
		res, err := a.RunTurn(ctx, "wait", nil)
		errCh <- err
		done <- res
	}()
	<-p.started
	cancel()
	select {
	case err := <-errCh:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("err = %v, want context.Canceled", err)
		}
		res := <-done
		if res == nil || res.StopReason != StopCancelled {
			t.Fatalf("result = %+v, want StopCancelled", res)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("RunTurn did not return after parent cancellation")
	}
}

func TestSteerQueuedAfterTurnDoesNotLeakIntoNextTurn(t *testing.T) {
	workDir := t.TempDir()
	p := provider.NewMockProvider()
	p.QueueSSE(sseFixture(t, "first", nil, nil))
	p.QueueSSE(sseFixture(t, "second", nil, nil))
	a := New(Options{
		Config:      testConfig(),
		Provider:    p,
		Registry:    newRegistry(t),
		Permissions: yoloPermissions(workDir),
		WorkDir:     workDir,
	})
	if _, err := a.RunTurn(context.Background(), "one", nil); err != nil {
		t.Fatalf("turn 1: %v", err)
	}
	// Steer is intentionally callable when idle for compatibility, but it must
	// not silently attach to an unrelated future turn.
	a.Steer("orphan steer")
	if _, err := a.RunTurn(context.Background(), "two", nil); err != nil {
		t.Fatalf("turn 2: %v", err)
	}
	for _, msg := range p.RequestSnapshot()[1].Messages {
		if strings.Contains(msg.Content, "orphan steer") {
			t.Fatalf("idle steer leaked into the next turn: %+v", p.RequestSnapshot()[1].Messages)
		}
	}
	if got := a.PendingSteers(); got != 0 {
		t.Fatalf("pending steers = %d, want 0", got)
	}
}

func TestCompactNilProviderReturnsError(t *testing.T) {
	workDir := t.TempDir()
	a := New(Options{
		Config:      testConfig(),
		Registry:    newRegistry(t),
		Permissions: yoloPermissions(workDir),
		WorkDir:     workDir,
	})
	_, err := a.Compact(context.Background(), "")
	if err == nil || !strings.Contains(err.Error(), "provider") {
		t.Fatalf("err = %v, want a clear provider error", err)
	}
}

func TestAutoCompactDoesNotLoopOnEveryStep(t *testing.T) {
	workDir := t.TempDir()
	writeFile(t, workDir, "big.txt", strings.Repeat("x", 20000))

	p := provider.NewMockProvider()
	// Turn 1: plain answer.
	p.QueueSSE(sseFixture(t, "one", nil, nil))
	// Turn 2: two tool steps plus a final answer. The summary call sits
	// between the two tool steps in the script.
	p.QueueSSE(sseFixture(t, "", []sseCall{
		{id: "read_1", name: tools.ToolRead, args: `{"path":"big.txt"}`},
	}, &provider.Usage{PromptTokens: 100, CompletionTokens: 1, TotalTokens: 101}))
	p.QueueSSE(sseFixture(t, "1. Goal: continue\n6. Next steps: retry", nil, nil))
	p.QueueSSE(sseFixture(t, "", []sseCall{
		{id: "read_2", name: tools.ToolRead, args: `{"path":"big.txt"}`},
	}, &provider.Usage{PromptTokens: 100, CompletionTokens: 1, TotalTokens: 101}))
	p.QueueSSE(sseFixture(t, "finished", nil, nil))

	cfg := testConfig()
	cfg.AutoCompactThreshold = 0.000001
	var events []Event
	a := New(Options{
		Config:      cfg,
		Provider:    p,
		Registry:    newRegistry(t),
		Permissions: yoloPermissions(workDir),
		WorkDir:     workDir,
		OnEvent:     func(ev Event) { events = append(events, ev) },
	})
	if _, err := a.RunTurn(context.Background(), "one", nil); err != nil {
		t.Fatalf("turn 1: %v", err)
	}
	res, err := a.RunTurn(context.Background(), "two", nil)
	if err != nil {
		t.Fatalf("turn 2: %v", err)
	}
	if res.StopReason != StopComplete || !strings.Contains(res.Text, "finished") {
		t.Fatalf("result = %+v", res)
	}
	if got := countEvents(events, EventCompact); got != 1 {
		t.Fatalf("compact events = %d, want 1 (no per-step compaction loop)", got)
	}
	if got := len(p.RequestSnapshot()); got != 5 {
		t.Fatalf("provider calls = %d, want 5", got)
	}
}

func TestCompactFallbackPreservesToolPairing(t *testing.T) {
	workDir := t.TempDir()
	p := provider.NewMockProvider()
	p.QueueSSE(sseFixture(t, "summary", nil, nil))
	a := New(Options{
		Config:      testConfig(),
		Provider:    p,
		Registry:    newRegistry(t),
		Permissions: yoloPermissions(workDir),
		WorkDir:     workDir,
	})
	history := []provider.Message{
		{Role: provider.RoleAssistant, ToolCalls: []provider.ToolCall{{ID: "a", Type: "function", Function: provider.ToolCallFunction{Name: "read"}}}},
		{Role: provider.RoleTool, ToolCallID: "a", Name: "read", Content: "a"},
		{Role: provider.RoleAssistant, Content: "note"},
		{Role: provider.RoleAssistant, ToolCalls: []provider.ToolCall{{ID: "b", Type: "function", Function: provider.ToolCallFunction{Name: "read"}}}},
		{Role: provider.RoleTool, ToolCallID: "b", Name: "read", Content: "b"},
		{Role: provider.RoleAssistant, Content: "more"},
		{Role: provider.RoleAssistant, ToolCalls: []provider.ToolCall{{ID: "c", Type: "function", Function: provider.ToolCallFunction{Name: "read"}}}},
		{Role: provider.RoleTool, ToolCallID: "c", Name: "read", Content: "c"},
		{Role: provider.RoleAssistant, Content: "end"},
		{Role: provider.RoleAssistant, Content: "tail"},
	}
	a.stateMu.Lock()
	a.history = history
	a.stateMu.Unlock()
	res, err := a.Compact(context.Background(), "")
	if err != nil {
		t.Fatalf("Compact: %v", err)
	}
	messages := res.Messages
	for i, msg := range messages {
		if msg.Role != provider.RoleTool {
			continue
		}
		found := false
		for j := i - 1; j >= 0; j-- {
			if messages[j].Role == provider.RoleAssistant {
				for _, tc := range messages[j].ToolCalls {
					if tc.ID == msg.ToolCallID {
						found = true
					}
				}
				break
			}
		}
		if !found {
			t.Fatalf("tool message %d is orphaned from its assistant call: %+v", i, messages)
		}
	}
}

func TestBashOnlyTurnDoesNotCommitEmptyCheckpoint(t *testing.T) {
	workDir := t.TempDir()
	path := writeFile(t, workDir, "a.txt", "original\n")
	cp, err := checkpoint.NewStore(t.TempDir(), "session")
	if err != nil {
		t.Fatalf("checkpoint store: %v", err)
	}

	p := provider.NewMockProvider()
	p.QueueSSE(sseFixture(t, "", []sseCall{
		{id: "edit", name: tools.ToolEdit, args: `{"path":"a.txt","old_string":"original","new_string":"edited"}`},
	}, &provider.Usage{PromptTokens: 10, CompletionTokens: 1, TotalTokens: 11}))
	p.QueueSSE(sseFixture(t, "edited", nil, nil))
	p.QueueSSE(sseFixture(t, "", []sseCall{
		{id: "bash", name: tools.ToolBash, args: `{"command":"touch marker"}`},
	}, &provider.Usage{PromptTokens: 10, CompletionTokens: 1, TotalTokens: 11}))
	p.QueueSSE(sseFixture(t, "ran bash", nil, nil))

	a := New(Options{
		Config:      testConfig(),
		Provider:    p,
		Registry:    newRegistry(t),
		Permissions: yoloPermissions(workDir),
		Checkpoints: cp,
		WorkDir:     workDir,
	})
	if _, err := a.RunTurn(context.Background(), "edit", nil); err != nil {
		t.Fatalf("edit turn: %v", err)
	}
	if got := len(cp.List()); got != 1 {
		t.Fatalf("checkpoints after edit = %d, want 1", got)
	}
	if _, err := a.RunTurn(context.Background(), "run bash", nil); err != nil {
		t.Fatalf("bash turn: %v", err)
	}
	if got := len(cp.List()); got != 1 {
		t.Fatalf("bash-only turn committed an empty checkpoint (turns = %d)", got)
	}
	if _, err := cp.Undo(); err != nil {
		t.Fatalf("Undo: %v", err)
	}
	if got := readFile(t, path); got != "original\n" {
		t.Fatalf("Undo did not restore the real edit: %q", got)
	}
}

func TestConfigSnapshotIsIndependent(t *testing.T) {
	cfg := config.Default()
	a := New(Options{Config: cfg, Provider: provider.NewMockProvider(), WorkDir: t.TempDir()})
	a.SetModel("deepseek-v4-pro")
	if got := a.Model(); got != "deepseek-v4-pro" {
		t.Fatalf("Model = %q", got)
	}
	if got := a.configSnapshot().Model; got != "deepseek-v4-pro" {
		t.Fatalf("snapshot model = %q", got)
	}
}
