//go:build !unix && !windows

package ext

import "os/exec"

// setProcessGroup is a no-op on platforms without Unix process groups.
func setProcessGroup(cmd *exec.Cmd) {}

// killProcessGroup terminates the direct child on platforms without Unix
// process groups.
func killProcessGroup(cmd *exec.Cmd) {
	if cmd != nil && cmd.Process != nil {
		_ = cmd.Process.Kill()
	}
}
