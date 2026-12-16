//go:build !linux

package main

import "time"

// This transport's fleetd is Linux-only. Never block on a foreign harness pipe.
func storeStdinReady(window time.Duration) bool { return false }
