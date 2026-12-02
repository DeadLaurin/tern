//go:build windows

package context

import "errors"

func mkfifo(path string) error {
	return errors.New("mkfifo is not supported on windows")
}
