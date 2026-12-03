//go:build windows

package ext

import (
	"os/exec"
	"strconv"
)

// setProcessGroup is a no-op on Windows; process-tree termination uses
// `taskkill /F /T /PID` in killProcessGroup.
func setProcessGroup(cmd *exec.Cmd) {}

// killProcessGroup terminates the child and all of its descendants on Windows
// so grandchildren holding inherited stdio pipes cannot outlive the parent or
// lock the test executable during cleanup.
func killProcessGroup(cmd *exec.Cmd) {
	if cmd == nil || cmd.Process == nil {
		return
	}
	pid := cmd.Process.Pid
	if pid > 0 {
		_ = exec.Command("taskkill", "/F", "/T", "/PID", strconv.Itoa(pid)).Run()
	}
	_ = cmd.Process.Kill()
}
