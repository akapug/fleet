package sock

import (
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"
)

func currentReadyRecord(t *testing.T, stateRoot string, extra map[string]any) {
	t.Helper()
	if runtime.GOOS != "linux" {
		t.Skip("linux /proc phase records")
	}
	boot, err := os.ReadFile("/proc/sys/kernel/random/boot_id")
	if err != nil {
		t.Fatal(err)
	}
	rec := map[string]any{"pid": os.Getpid(), "boot_id": strings.TrimSpace(string(boot)),
		"start_ticks": startTicks(os.Getpid()), "phase": phaseReady, "since": 0}
	for k, v := range extra {
		rec[k] = v
	}
	raw, err := json.Marshal(rec)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(stateRoot, phaseFile), raw, 0o600); err != nil {
		t.Fatal(err)
	}
}

// A ready record not yet warm, inside the warm bound its front gave (warm_by), is still that front's start: the
// hello deadline is waited out, as a "starting" one is.
func TestAHelloDeadlineToAReadyFrontNotYetWarmIsAStart(t *testing.T) {
	state, sockPath := servedRoot(t)
	currentReadyRecord(t, state, map[string]any{"warm_by": float64(time.Now().Add(time.Minute).Unix())})
	stop := silentFront(t, sockPath)
	defer stop()
	_, err := Dial(sockPath, 100*time.Millisecond)
	if !errors.Is(err, os.ErrDeadlineExceeded) {
		t.Fatalf("dial said %v, not one hello deadline", err)
	}
	if !Restarting(sockPath, err) {
		t.Fatal("Restarting(hello deadline, ready but not warm inside warm_by) = false: a hook would miss the front in its start pass")
	}
	if !Starting(sockPath) {
		t.Fatal("Starting = false for a ready front not yet warm inside its warm bound")
	}
}

func TestAReadyFrontWarmOrPastItsWarmBoundIsReady(t *testing.T) {
	for name, extra := range map[string]map[string]any{
		"warm":         {"warm": float64(time.Now().Unix()), "warm_by": float64(time.Now().Add(time.Minute).Unix())},
		"past warm_by": {"warm_by": float64(time.Now().Add(-time.Second).Unix())},
		"no warm_by":   {},
	} {
		t.Run(name, func(t *testing.T) {
			state, sockPath := servedRoot(t)
			currentReadyRecord(t, state, extra)
			stop := silentFront(t, sockPath)
			defer stop()
			_, err := Dial(sockPath, 100*time.Millisecond)
			if !errors.Is(err, os.ErrDeadlineExceeded) {
				t.Fatalf("dial said %v, not one hello deadline", err)
			}
			if Restarting(sockPath, err) || Starting(sockPath) {
				t.Fatalf("a ready front (%s) read as a start: its stall would be waited out", name)
			}
		})
	}
}
