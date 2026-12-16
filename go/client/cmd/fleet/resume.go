package main

import (
	"fmt"
	"os"
	"strconv"
	"strings"
	"syscall"
	"time"
)

// resumeCold hands a call fleetd did not answer to the wrapper the render named,
// in this same process, the way bin/fleet-hookres does: `WRAPPER --resume cold
// KIND NAME EVENT BUDGET WHAT CHILD...`. The wrapper runs the cold command under
// what is left of the hook's budget, read off FLEET_HOOK_T0, so the harness's
// outer deadline still holds, and its own ladder says what a failure lost.
// The payload goes back on fd 0 from an unlinked file: this client already
// read the stream. Returns only when the hand-off failed.
func resumeCold(payload []byte, tail []string, began time.Time) error {
	if err := payloadOnStdin(payload); err != nil {
		return fmt.Errorf("guard NOT run: %w", err)
	}
	argv := append([]string{tail[0], "--resume", "cold"}, tail[1:]...)
	err := syscall.Exec(tail[0], argv, resumeEnv(began))
	return fmt.Errorf("guard NOT run: exec %s: %w", tail[0], err)
}

func payloadOnStdin(payload []byte) error {
	f, err := os.CreateTemp("", "fleetc-hook-")
	if err != nil {
		return err
	}
	defer f.Close()
	if err := os.Remove(f.Name()); err != nil {
		return err
	}
	if _, err := f.Write(payload); err != nil {
		return err
	}
	if _, err := f.Seek(0, 0); err != nil {
		return err
	}
	return onStdin(int(f.Fd()))
}

// resumeEnv is this environment with FLEET_HOOK_T0 at the moment the call
// began, on the /proc/uptime clock the wrapper reads. With no such clock the
// variable goes unset and the wrapper starts its own budget.
func resumeEnv(began time.Time) []string {
	var env []string
	for _, kv := range os.Environ() {
		if !strings.HasPrefix(kv, "FLEET_HOOK_T0=") {
			env = append(env, kv)
		}
	}
	raw, err := os.ReadFile("/proc/uptime")
	if err != nil {
		return env
	}
	words := strings.Fields(string(raw))
	if len(words) == 0 {
		return env
	}
	now, err := strconv.ParseFloat(words[0], 64)
	if err != nil {
		return env
	}
	return append(env, fmt.Sprintf("FLEET_HOOK_T0=%.2f", now-time.Since(began).Seconds()))
}
