//go:build !linux

package main

import "errors"

// A rendered hook names a release binary, and releases are linux only.
func onStdin(int) error { return errors.New("no hand-off off linux") }
