//go:build !windows

package session

import (
	"os"
	"syscall"
)

// lockFileExclusive takes an advisory exclusive lock on f, blocking until it
// is available. The lock is shared across processes so concurrent appends to
// one transcript cannot interleave partial JSONL lines.
func lockFileExclusive(f *os.File) error {
	return syscall.Flock(int(f.Fd()), syscall.LOCK_EX)
}

// unlockFile releases a lock acquired with lockFileExclusive.
func unlockFile(f *os.File) error {
	return syscall.Flock(int(f.Fd()), syscall.LOCK_UN)
}
