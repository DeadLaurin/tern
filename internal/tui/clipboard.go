package tui

import (
	"bytes"
	"context"
	"encoding/binary"
	"fmt"
	"io"
	"os/exec"
	"runtime"
	"time"
	"unicode/utf16"
)

// clipboardTimeout bounds how long the TUI will wait for a system clipboard
// helper. A stuck helper must never freeze the event loop, so copy commands are
// given a short deadline and otherwise treated as unavailable.
const clipboardTimeout = 2 * time.Second

// clipboardCandidates lists the helper commands used on each platform, in
// preference order. Linux has no single standard, so Wayland and both X11
// clipboard tools are tried before giving up.
type clipboardCommand struct {
	name string
	args []string
}

func clipboardCommands(goos string) []clipboardCommand {
	switch goos {
	case "darwin":
		return []clipboardCommand{{name: "pbcopy"}}
	case "windows":
		return []clipboardCommand{{name: "clip"}}
	default:
		return []clipboardCommand{
			{name: "wl-copy"},
			{name: "xclip", args: []string{"-selection", "clipboard"}},
			{name: "xsel", args: []string{"--clipboard", "--input"}},
		}
	}
}

// clipboardInput encodes text for the platform's clipboard helper. Windows
// clip.exe expects UTF-16LE with a BOM; piping raw UTF-8 turns non-ASCII text
// into mojibake.
func clipboardInput(text, goos string) []byte {
	if goos != "windows" {
		return []byte(text)
	}
	runes := utf16.Encode([]rune(text))
	out := make([]byte, 2+len(runes)*2)
	out[0], out[1] = 0xFF, 0xFE
	for i, r := range runes {
		binary.LittleEndian.PutUint16(out[2+i*2:], r)
	}
	return out
}

// copyToClipboard writes text to the host clipboard using the platform's
// native helper. It returns an error when no helper is installed or every
// candidate fails, letting the caller surface a useful status message.
func copyToClipboard(text string) error {
	return copyToClipboardContext(context.Background(), text, runtime.GOOS)
}

func copyToClipboardWithGOOS(text, goos string) error {
	return copyToClipboardContext(context.Background(), text, goos)
}

func copyToClipboardContext(ctx context.Context, text, goos string) error {
	var lastErr error
	for _, candidate := range clipboardCommands(goos) {
		path, err := exec.LookPath(candidate.name)
		if err != nil {
			lastErr = err
			continue
		}
		if err := runClipboardCommand(ctx, path, candidate.args, text, goos); err != nil {
			lastErr = err
			continue
		}
		return nil
	}
	if lastErr == nil {
		lastErr = fmt.Errorf("no clipboard helper available")
	}
	return fmt.Errorf("clipboard: %w", lastErr)
}

func runClipboardCommand(ctx context.Context, path string, args []string, text, goos string) error {
	ctx, cancel := context.WithTimeout(ctx, clipboardTimeout)
	defer cancel()
	cmd := exec.CommandContext(ctx, path, args...)
	stdin, err := cmd.StdinPipe()
	if err != nil {
		return err
	}
	if err := cmd.Start(); err != nil {
		return err
	}
	data := clipboardInput(text, goos)
	if _, err := io.Copy(stdin, bytes.NewReader(data)); err != nil {
		_ = stdin.Close()
		_ = cmd.Wait()
		return err
	}
	if err := stdin.Close(); err != nil {
		_ = cmd.Wait()
		return err
	}
	return cmd.Wait()
}
