//go:build !linux

package main

// chatFiltered is Linux-only (/proc/<pid>/stat and /proc/<pid>/fd); non-Linux hosts such as
// macOS have no /proc, so return "" rather than failing with ENOENT and blocking read cursor
// advancement on every piped read.
func chatFiltered() string { return "" }
