package tui

import (
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"strings"
	"testing"
	"unicode/utf16"

	tea "github.com/charmbracelet/bubbletea"

	"github.com/tern-agent/tern/internal/agent"
)

func TestStaleTurnDoneDoesNotCancelNewTurn(t *testing.T) {
	m := newTestModel(t, Options{})
	m.running = true
	m.turnID = 2
	m.turnIDTag.Store(2)

	m.Update(turnDoneMsg{turnID: 1, err: context.Canceled})
	if !m.running {
		t.Fatal("stale turnDoneMsg stopped the active turn")
	}
	if m.turnID != 2 {
		t.Fatalf("turnID = %d, want 2", m.turnID)
	}

	m.Update(turnDoneMsg{turnID: 2, result: &agent.TurnResult{StopReason: agent.StopComplete}})
	if m.running {
		t.Fatal("matching turnDoneMsg did not finish the turn")
	}
}

func TestNilConfigAndNegativeWidthsDoNotPanic(t *testing.T) {
	m := newTestModel(t, Options{})
	m.opts.Config = nil
	if cmd := m.openModelModal(); cmd == nil {
		// DeepSeek's local list is empty without pricing; opening the modal must
		// still be safe even when there is nothing to fetch.
	}
	if got := m.costText(); !strings.Contains(got, "Cost:") {
		t.Fatalf("costText = %q", got)
	}
	_ = RenderMarkdown("---", -10, false)
	_ = RenderMarkdown("---", -10, true)
	if got := truncateCell("anything", -1); got != "" {
		t.Fatalf("truncateCell negative max = %q, want empty", got)
	}
}

func TestEntrySpansMatchRenderedLineNumbers(t *testing.T) {
	m := newTestModel(t, Options{})
	m.entries = []*transcriptEntry{
		{kind: entryUser, text: "first prompt"},
		{kind: entryAssistant, text: "answer line one\nanswer line two"},
		{kind: entryInfo, text: "an informational note"},
		{kind: entryUser, text: "final prompt"},
	}
	m.dirty = true
	_ = m.View()

	if len(m.entrySpans) != len(m.entries) {
		t.Fatalf("spans = %d, want %d", len(m.entrySpans), len(m.entries))
	}
	expected := 0
	for i, entry := range m.entries {
		span := m.entrySpans[i]
		if span.entry != entry {
			t.Fatalf("span %d points at the wrong entry", i)
		}
		lines := lineCount(m.renderEntry(entry))
		if span.start != expected || span.end != expected+lines {
			t.Fatalf("span %d = [%d,%d), want [%d,%d)", i, span.start, span.end, expected, expected+lines)
		}
		expected += lines + 1
	}
	// The entry that starts after a "\n\n" join must be found at its real line.
	lines := strings.Split(m.content, "\n")
	second := m.entrySpans[1]
	if second.start >= len(lines) || !strings.Contains(stripANSI(lines[second.start]), "answer line one") {
		t.Fatalf("entry 1 start line %d does not contain its first rendered line", second.start)
	}
}

func TestDisplayWidthAndTruncateCellUnicode(t *testing.T) {
	cases := []struct {
		text string
		want int
	}{
		{"你好", 4},
		{"👨‍👩‍👧", 2},
		{"\x1b[31mred\x1b[0m", 3},
		{"a\tb", 9},
	}
	for _, tc := range cases {
		if got := displayWidth(tc.text); got != tc.want {
			t.Errorf("displayWidth(%q) = %d, want %d", tc.text, got, tc.want)
		}
	}

	truncated := []struct {
		text string
		max  int
	}{
		{"你好世界", 3},
		{"👨‍👩‍👧 family", 2},
		{"\x1b[31mhello\x1b[0m", 4},
		{"abcdef", 1},
	}
	for _, tc := range truncated {
		got := truncateCell(tc.text, tc.max)
		if w := displayWidth(got); w > tc.max {
			t.Errorf("truncateCell(%q,%d) = %q width %d > max", tc.text, tc.max, got, w)
		}
	}
	if got := truncateCell("abc", 0); got != "" {
		t.Fatalf("truncateCell max 0 = %q, want empty", got)
	}
	if got := truncateCell("abc", -5); got != "" {
		t.Fatalf("truncateCell negative max = %q, want empty", got)
	}
	if got := truncateCell("你好世界", 4); displayWidth(got) > 4 {
		t.Fatalf("wide text exceeded max: %q width %d", got, displayWidth(got))
	}
	if got := truncateCell("你好", 4); got != "你好" {
		t.Fatalf("wide text within width changed: %q", got)
	}
}

func TestEditorClickAfterCursorAccountsForMarker(t *testing.T) {
	e := newEditor()
	e.SetValue("abc")
	e.SetCursor(1) // marker is rendered at visual column 1
	st := newStyles(true)
	_ = e.View(80, st)
	// Plain mode prefix is "> " (2 cells). Character 'c' (rune 2) is rendered
	// one cell right of where it would be without the cursor marker.
	if got := e.OffsetAt(0, 2+3); got != 2 {
		t.Fatalf("OffsetAt after marker = %d, want 2", got)
	}
	if got := e.OffsetAt(0, 2+1); got != 1 {
		t.Fatalf("OffsetAt at marker = %d, want 1", got)
	}
}

func TestEditorSelectionReplaceAndWrappedVerticalMovement(t *testing.T) {
	e := newEditor()
	e.SetValue("hello world")
	e.SetSelection(6, 11)
	e.Backspace()
	if got := e.Value(); got != "hello " {
		t.Fatalf("backspace after selection = %q, want %q", got, "hello ")
	}
	e.SetValue("hello world")
	e.SetSelection(0, 5)
	e.InsertRunes("bye")
	if got := e.Value(); got != "bye world" {
		t.Fatalf("typing after selection = %q, want %q", got, "bye world")
	}

	e.AddHistory("older history")
	long := "aaaa bbbb cccc dddd eeee ffff gggg"
	e.SetValue(long)
	_ = e.View(14, newStyles(true))
	e.SetCursor(len([]rune(long)))
	before := e.cursor
	e.MoveUp()
	if e.Value() != long {
		t.Fatalf("MoveUp jumped to history: %q", e.Value())
	}
	if e.cursor >= before {
		t.Fatalf("MoveUp did not move to the previous visual row: cursor %d -> %d", before, e.cursor)
	}
	up := e.cursor
	e.MoveDown()
	if e.Value() != long {
		t.Fatalf("MoveDown jumped to history: %q", e.Value())
	}
	if e.cursor <= up {
		t.Fatalf("MoveDown did not move back down: cursor %d -> %d", up, e.cursor)
	}
}

func TestEventBusRingBufferAndDeltaCoalescing(t *testing.T) {
	b := newEventBus()
	defer b.Close()

	b.Push(agentEventMsg{turnID: 7, event: agent.Event{Type: agent.EventTextDelta, Text: "a"}})
	b.Push(agentEventMsg{turnID: 7, event: agent.Event{Type: agent.EventTextDelta, Text: "b"}})
	b.Push(agentEventMsg{turnID: 7, event: agent.Event{Type: agent.EventToolStart, ToolName: "read"}})
	b.Push(agentEventMsg{turnID: 7, event: agent.Event{Type: agent.EventTextDelta, Text: "c"}})
	b.Push(agentEventMsg{turnID: 7, event: agent.Event{Type: agent.EventTextDelta, Text: "d"}})

	first, ok := b.pop()
	if !ok {
		t.Fatal("pop failed")
	}
	ev := first.(agentEventMsg).event
	if ev.Text != "ab" || ev.Type != agent.EventTextDelta {
		t.Fatalf("coalesced delta = %+v, want text 'ab'", ev)
	}
	second, _ := b.pop()
	if second.(agentEventMsg).event.Type != agent.EventToolStart {
		t.Fatalf("non-delta event was dropped or merged: %+v", second)
	}
	third, _ := b.pop()
	if ev := third.(agentEventMsg).event; ev.Text != "cd" {
		t.Fatalf("delta after non-delta = %+v, want text 'cd'", ev)
	}
	b.mu.Lock()
	empty := b.size == 0
	b.mu.Unlock()
	if !empty {
		t.Fatal("queue should be empty")
	}

	// Exercise ring growth and FIFO order past the initial capacity.
	const n = 50
	for i := 0; i < n; i++ {
		b.Push(cmdResultMsg{text: fmt.Sprintf("%d", i)})
	}
	for i := 0; i < n; i++ {
		msg, ok := b.pop()
		if !ok {
			t.Fatalf("pop %d failed", i)
		}
		if got := msg.(cmdResultMsg).text; got != fmt.Sprintf("%d", i) {
			t.Fatalf("pop %d = %q", i, got)
		}
	}
}

func TestClipboardUTF16BOMAndAsyncCommand(t *testing.T) {
	data := clipboardInput("héllo 🌍", "windows")
	if len(data) < 2 || data[0] != 0xFF || data[1] != 0xFE {
		t.Fatalf("windows clipboard input missing UTF-16LE BOM: % x", data)
	}
	units := make([]uint16, (len(data)-2)/2)
	for i := range units {
		units[i] = binary.LittleEndian.Uint16(data[2+i*2:])
	}
	if got := string(utf16.Decode(units)); got != "héllo 🌍" {
		t.Fatalf("decoded clipboard text = %q", got)
	}
	if got := clipboardInput("plain", "darwin"); string(got) != "plain" {
		t.Fatalf("non-windows clipboard input changed: %q", got)
	}

	m := newTestModel(t, Options{})
	var copied string
	m.clipboardFn = func(s string) error {
		copied = s
		return nil
	}
	cmd := m.copyText("hello clipboard")
	if cmd == nil {
		t.Fatal("copyText returned no async command")
	}
	if copied != "" {
		t.Fatal("copyText blocked and copied synchronously")
	}
	m.Update(cmd())
	if copied != "hello clipboard" {
		t.Fatalf("async copied = %q", copied)
	}
	if !strings.Contains(m.statusMsg, "Copied message") {
		t.Fatalf("status after async copy = %q", m.statusMsg)
	}
}

func TestGitInputPreservedOnErrorBusyGuardAndStaleDiff(t *testing.T) {
	m := newTestModel(t, Options{})
	m.activeModal = modalGit
	m.gitModal.commitInput = []rune("keep this message")
	cmd := m.runGitCommitCmd(false)
	if cmd == nil {
		t.Fatal("runGitCommitCmd returned nil")
	}
	if got := string(m.gitModal.commitInput); got != "keep this message" {
		t.Fatalf("commit input cleared before completion: %q", got)
	}
	m.handleGitActionMsg(gitActionMsg{text: "Git commit", err: errors.New("boom"), refreshGit: false})
	if got := string(m.gitModal.commitInput); got != "keep this message" {
		t.Fatalf("commit input cleared after error: %q", got)
	}
	if m.gitModal.busy {
		t.Fatal("busy flag was not cleared after error")
	}

	m.gitModal.busy = true
	if cmd := m.runGitPushCmd(); cmd != nil {
		t.Fatal("push started while another git write was in progress")
	}
	if cmd := m.stageAllCmd(true); cmd != nil {
		t.Fatal("stage-all started while another git write was in progress")
	}
	m.gitModal.busy = false

	m.gitModal.diffPath = "new.go"
	m.gitModal.diffSeq = 5
	m.gitModal.diffLines = []string{"current diff"}
	m.handleGitDiffMsg(gitDiffMsg{path: "old.go", diff: "old diff", seq: 5})
	if got := strings.Join(m.gitModal.diffLines, "\n"); got != "current diff" {
		t.Fatalf("stale path overwrote diff: %q", got)
	}
	m.handleGitDiffMsg(gitDiffMsg{path: "new.go", diff: "old diff", seq: 4})
	if got := strings.Join(m.gitModal.diffLines, "\n"); got != "current diff" {
		t.Fatalf("stale sequence overwrote diff: %q", got)
	}
	m.handleGitDiffMsg(gitDiffMsg{path: "new.go", diff: "fresh diff", seq: 5})
	if got := strings.Join(m.gitModal.diffLines, "\n"); got != "fresh diff" {
		t.Fatalf("matching diff not applied: %q", got)
	}
}

func TestProviderSetupCtrlCQuits(t *testing.T) {
	m := newTestModel(t, Options{NeedsSetup: true})
	if m.activeModal != modalProvider {
		t.Fatalf("activeModal = %v, want provider", m.activeModal)
	}
	cmd := m.handleModalKey(tea.KeyMsg{Type: tea.KeyCtrlC})
	if cmd == nil {
		t.Fatal("Ctrl+C on first-run provider modal returned no command")
	}
	if _, ok := cmd().(tea.QuitMsg); !ok {
		t.Fatalf("Ctrl+C command = %T, want tea.QuitMsg", cmd())
	}
	if m.activeModal != modalNone {
		t.Fatalf("provider modal still active after Ctrl+C: %v", m.activeModal)
	}
}

func TestHelpModalIncludesEveryBuiltinCommand(t *testing.T) {
	m := newTestModel(t, Options{})
	items := m.helpItems()
	byName := make(map[string]helpItem, len(items))
	for _, item := range items {
		if _, dup := byName[item.name]; dup {
			t.Fatalf("duplicate help item %q", item.name)
		}
		byName[item.name] = item
	}
	if len(byName) != len(builtinCommands) {
		t.Fatalf("help has %d builtins, registry has %d", len(byName), len(builtinCommands))
	}
	for _, spec := range builtinCommands {
		item, ok := byName[spec.name]
		if !ok {
			t.Fatalf("help modal is missing /%s", spec.name)
		}
		if item.usage != spec.usage || item.detail != spec.description {
			t.Fatalf("help item /%s out of sync with registry: %+v vs %+v", spec.name, item, spec)
		}
	}
	if len(builtinCommandNames) != len(builtinCommands) {
		t.Fatalf("builtinCommandNames has %d entries, want %d", len(builtinCommandNames), len(builtinCommands))
	}
	for _, spec := range builtinCommands {
		if builtinCommandDescriptions[spec.name] != spec.description {
			t.Fatalf("description for /%s out of sync", spec.name)
		}
	}
}
