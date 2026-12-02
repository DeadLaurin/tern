package acp

import (
	"testing"
	"time"
)

func TestReadLoopStaysResponsiveWhileTurnActive(t *testing.T) {
	prov := newBlockingProvider()
	rt := newTestRuntime(t, prov)
	c, _ := newTestClient(t, rt.srv)
	c.wait(c.request("initialize", map[string]any{"protocolVersion": 1}))

	promptID := c.request("session/prompt", map[string]any{
		"sessionId": rt.session.ID(),
		"prompt":    []map[string]any{{"type": "text", "text": "hang"}},
	})
	select {
	case <-prov.started:
	case <-time.After(5 * time.Second):
		t.Fatal("turn did not start")
	}

	// SetModel must not block behind the active turn.
	modelID := c.request("session/set_model", map[string]any{
		"sessionId": rt.session.ID(),
		"modelId":   "deepseek-v4-pro",
	})
	modelResp := c.waitIn(modelID, 2*time.Second)
	if modelResp == nil {
		t.Fatal("set_model was blocked by an active turn")
	}
	if errValue := modelResp["error"]; errValue != nil {
		t.Fatalf("set_model failed: %v", errValue)
	}

	// Session switching takes the run lock, so it must fail fast instead of
	// blocking the read loop.
	loadID := c.request("session/load", map[string]any{
		"sessionId": rt.session.ID(),
		"cwd":       rt.workDir,
	})
	loadResp := c.waitIn(loadID, 2*time.Second)
	if loadResp == nil {
		t.Fatal("session/load deadlocked the read loop during an active turn")
	}
	if loadResp["error"] == nil {
		t.Fatalf("session/load unexpectedly succeeded during an active turn: %+v", loadResp)
	}

	// Cancellation must be processed even though the turn is still running.
	cancelID := c.request("session/cancel", map[string]any{"sessionId": rt.session.ID()})
	cancelResp := c.waitIn(cancelID, 2*time.Second)
	if cancelResp == nil {
		t.Fatal("session/cancel was blocked by an active turn")
	}
	result, _ := cancelResp["result"].(map[string]any)
	if result["cancelled"] != true {
		t.Fatalf("cancel result = %+v, want cancelled", cancelResp)
	}

	// The prompt itself must finish with a cancelled stop reason.
	promptResp := c.waitIn(promptID, 5*time.Second)
	if promptResp == nil {
		t.Fatal("prompt did not finish after cancellation")
	}
	pres, _ := promptResp["result"].(map[string]any)
	if pres["stopReason"] != "cancelled" {
		t.Fatalf("prompt stopReason = %v, want cancelled", pres["stopReason"])
	}
}
