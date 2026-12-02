//go:build windows

package session

import "os"

// lockFileExclusive is a no-op on Windows. File appends still go through a
// single O_APPEND write per record, which the OS serializes for small writes;
// a full LockFileEx implementation can replace this without changing callers.
func lockFileExclusive(f *os.File) error { return nil }

// unlockFile is a no-op on Windows.
func unlockFile(f *os.File) error { return nil }
