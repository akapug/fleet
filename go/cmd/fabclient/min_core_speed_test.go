package main

import (
	"fmt"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet-gen5/go/fabclient"
)

// TestMinCoreSpeedEqualsAndEnvParity verifies gen3 computeoptions.py parity for
// --min-core-speed=VAL (equals syntax), --min-core-speed VAL, FAB_MIN_CORE_SPEED,
// last-flag-wins precedence, flag-over-env precedence, and invalid value rejection.
func TestMinCoreSpeedEqualsAndEnvParity(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	prevEnv, hadEnv := os.LookupEnv("FAB_MIN_CORE_SPEED")
	_ = os.Unsetenv("FAB_MIN_CORE_SPEED")
	t.Cleanup(func() {
		if hadEnv {
			_ = os.Setenv("FAB_MIN_CORE_SPEED", prevEnv)
		} else {
			_ = os.Unsetenv("FAB_MIN_CORE_SPEED")
		}
	})

	repoDir, tree := initGitBranchRepo(t, "feat/min-core-speed-parity")
	var mu sync.Mutex
	var submits []map[string]any
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			mu.Lock()
			idx := len(submits) + 1
			submits = append(submits, req)
			mu.Unlock()
			return map[string]any{
				"ok":         true,
				"job":        fmt.Sprintf("job_speed_%d", idx),
				"project_id": "demo",
				"state":      "ACCEPTED",
			}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	submit := func(extra ...string) (int, string, map[string]any) {
		t.Helper()
		mu.Lock()
		before := len(submits)
		mu.Unlock()
		args := []string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--detach", "--quiet"}
		args = append(args, extra...)
		args = append(args, "--", "true")
		code, _, stderr := captureRun(args)
		mu.Lock()
		defer mu.Unlock()
		if len(submits) == before {
			return code, stderr, nil
		}
		return code, stderr, submits[len(submits)-1]
	}

	// 1. --min-core-speed=0.5 (equals syntax) + --strict carries exact placement fields.
	code, stderr, req := submit("--min-core-speed=0.5", "--strict", "p0 gate holds LAND_GATE_MIN_CORE_SPEED")
	if code != 0 || req == nil {
		t.Fatalf("--min-core-speed=0.5 exit=%d req=%v stderr=%q", code, req, stderr)
	}
	pl, _ := req["placement"].(map[string]any)
	if fabclient.NumInt(pl["min_core_speed_milli"]) != 500 || fabclient.Str(pl["strict"]) != "p0 gate holds LAND_GATE_MIN_CORE_SPEED" {
		t.Fatalf("--min-core-speed=0.5 placement=%v, want min_core_speed_milli=500 and strict reason", pl)
	}

	// 2. --min-core-speed 0.5 (space-separated) carries placement.min_core_speed_milli=500.
	code, stderr, req = submit("--min-core-speed", "0.5")
	if code != 0 || req == nil {
		t.Fatalf("--min-core-speed 0.5 exit=%d req=%v stderr=%q", code, req, stderr)
	}
	pl, _ = req["placement"].(map[string]any)
	if fabclient.NumInt(pl["min_core_speed_milli"]) != 500 {
		t.Fatalf("--min-core-speed 0.5 placement=%v, want min_core_speed_milli=500", pl)
	}

	// 3. Repeated flag: last wins (--min-core-speed 0.25 --min-core-speed=0.6 -> 600).
	code, stderr, req = submit("--min-core-speed", "0.25", "--min-core-speed=0.6")
	if code != 0 || req == nil {
		t.Fatalf("repeated --min-core-speed exit=%d req=%v stderr=%q", code, req, stderr)
	}
	pl, _ = req["placement"].(map[string]any)
	if fabclient.NumInt(pl["min_core_speed_milli"]) != 600 {
		t.Fatalf("repeated --min-core-speed placement=%v, want min_core_speed_milli=600", pl)
	}

	// 4. FAB_MIN_CORE_SPEED fallback and flag-wins-over-env precedence.
	_ = os.Setenv("FAB_MIN_CORE_SPEED", "0.4")
	code, stderr, req = submit()
	if code != 0 || req == nil {
		t.Fatalf("FAB_MIN_CORE_SPEED=0.4 exit=%d req=%v stderr=%q", code, req, stderr)
	}
	pl, _ = req["placement"].(map[string]any)
	if fabclient.NumInt(pl["min_core_speed_milli"]) != 400 {
		t.Fatalf("FAB_MIN_CORE_SPEED=0.4 placement=%v, want min_core_speed_milli=400", pl)
	}

	code, stderr, req = submit("--min-core-speed=0.75")
	if code != 0 || req == nil {
		t.Fatalf("--min-core-speed=0.75 over env exit=%d req=%v stderr=%q", code, req, stderr)
	}
	pl, _ = req["placement"].(map[string]any)
	if fabclient.NumInt(pl["min_core_speed_milli"]) != 750 {
		t.Fatalf("flag over env placement=%v, want min_core_speed_milli=750", pl)
	}
	_ = os.Unsetenv("FAB_MIN_CORE_SPEED")

	// 5. Invalid --min-core-speed=VAL values refuse with the speed error before any submit.
	for _, bad := range []string{"--min-core-speed=", "--min-core-speed=0", "--min-core-speed=1.2345", "--min-core-speed=fast"} {
		code, stderr, req = submit(bad)
		if code == 0 || req != nil || !strings.Contains(stderr, "--min-core-speed / FAB_MIN_CORE_SPEED") {
			t.Fatalf("%s: exit=%d req=%v stderr=%q, want refusal naming --min-core-speed / FAB_MIN_CORE_SPEED", bad, code, req, stderr)
		}
	}
}
