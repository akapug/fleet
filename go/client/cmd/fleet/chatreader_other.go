//go:build !linux

package main

// chatWaitNoReader is the linux client's own-stdout check; releases are linux only, so elsewhere fleetd's check stands alone.
func chatWaitNoReader() string { return "" }
