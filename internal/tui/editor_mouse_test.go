package tui

import (
	"testing"

	tea "github.com/charmbracelet/bubbletea"
)

func TestEditorClickPositionAndDragCopy(t *testing.T) {
	m := New(Options{NoColor: true, WorkDir: t.TempDir()})
	m.width = 80
	m.height = 24
	var copied string
	m.clipboardFn = func(s string) error {
		copied = s
		return nil
	}

	m.ed.SetValue("hello world from tern")
	// Render once so editor geometry and visual row spans are populated.
	_ = m.View()

	// In NoColor/plain mode: borderX=0, borderY=0, promptPrefix="> " (width 2).
	// Clicking on 'w' (index 6 in "hello world from tern") => X = editorX + 2 + 6.
	clickX := m.editorX + 2 + 6
	clickY := m.editorY
	m.Update(tea.MouseMsg{
		X:      clickX,
		Y:      clickY,
		Button: tea.MouseButtonLeft,
		Action: tea.MouseActionPress,
	})
	if got := m.ed.Cursor(); got != 6 {
		t.Fatalf("cursor after click = %d, want 6", got)
	}

	// Drag across "world" (indices 6..11) and release -> copies "world".
	m.Update(tea.MouseMsg{
		X:      m.editorX + 2 + 11,
		Y:      clickY,
		Button: tea.MouseButtonLeft,
		Action: tea.MouseActionMotion,
	})
	_, releaseCmd := m.Update(tea.MouseMsg{
		X:      m.editorX + 2 + 11,
		Y:      clickY,
		Button: tea.MouseButtonLeft,
		Action: tea.MouseActionRelease,
	})
	runCmd(t, m, releaseCmd)
	if copied != "world" {
		t.Fatalf("copied after drag = %q, want %q", copied, "world")
	}

	// Right-click with no selection copies the entire unsent draft prompt.
	m.ed.ClearSelection()
	copied = ""
	_, rightCmd := m.Update(tea.MouseMsg{
		X:      clickX,
		Y:      clickY,
		Button: tea.MouseButtonRight,
		Action: tea.MouseActionPress,
	})
	runCmd(t, m, rightCmd)
	if copied != "hello world from tern" {
		t.Fatalf("copied after right-click = %q, want full draft", copied)
	}

	// Alt+C copies the full draft prompt as well.
	copied = ""
	_, altCmd := m.Update(tea.KeyMsg{Type: tea.KeyRunes, Runes: []rune{'c'}, Alt: true})
	runCmd(t, m, altCmd)
	if copied != "hello world from tern" {
		t.Fatalf("copied after Alt+C = %q, want full draft", copied)
	}
}
