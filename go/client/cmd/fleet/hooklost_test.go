package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// A call fleetc-hook sent and lost is judged here and never asked again: exit 0 and a counted row for a front that did
// not answer, the loud non-blocking miss for a body that crashed. No socket stands, so a dial would say so.
func TestLostHookCallIsJudgedWithoutAsking(t *testing.T) {
	bin := buildClient(t)
	for code, want := range map[string]int{"call_failed": 0, "hook_deadline": 0, "hook_failed": 1} {
		state := t.TempDir()
		cmd := exec.Command(bin, "hook", "--sock", filepath.Join(state, "run", "fleetd.sock"), "--timeout", "2000", "--lost", code)
		cmd.Env = []string{"PATH=" + os.Getenv("PATH"), "HOME=" + state}
		cmd.Stdin = strings.NewReader(`{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"ls"}}`)
		out, _ := cmd.CombinedOutput()
		if got := cmd.ProcessState.ExitCode(); got != want {
			t.Errorf("%s: exit %d, want %d: %s", code, got, want, out)
		}
		if strings.Contains(string(out), "dial") {
			t.Errorf("%s: it asked the front: %s", code, out)
		}
	}
}

func TestLostHookCallRowSaysTheWaitAndHowItEnded(t *testing.T) {
	for _, tc := range []struct {
		name       string
		env        []string
		wantWaitMs int64
		wantDetail string
	}{
		{"timed out", []string{"FLEETC_HOOK_WAITED_MS=8009", "FLEETC_HOOK_LOST=timed out"}, 8000, "asked by fleetc-hook: timed out"},
		{"closed", []string{"FLEETC_HOOK_WAITED_MS=137", "FLEETC_HOOK_LOST=closed"}, 0, "asked by fleetc-hook: closed"},
		{"absent", nil, 0, "asked by fleetc-hook"},
		{"waited unreadable", []string{"FLEETC_HOOK_WAITED_MS=junk", "FLEETC_HOOK_LOST=timed out"}, 0, "asked by fleetc-hook: timed out"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			state, sockPath := runDir(t)
			_, errOut, rc := runCLIEnv(t, tc.env, hookStdin, "hook", "--sock", sockPath, "--timeout", "2000", "--lost", "call_failed")
			if rc != 0 {
				t.Fatalf("exit %d: %s", rc, errOut)
			}
			rows := counterRows(t, state)
			if len(rows) != 1 {
				t.Fatalf("%d rows, want 1: %v", len(rows), rows)
			}
			row := rows[0]
			if got, want := row["detail"], tc.wantDetail; got != want {
				t.Errorf("detail %v, want %v", got, want)
			}
			ms, ok := row["waited_ms"].(float64)
			if !ok {
				t.Fatalf("no waited_ms: %v", row)
			}
			if tc.wantWaitMs > 0 {
				if ms < float64(tc.wantWaitMs) {
					t.Errorf("waited_ms %v, at least %d: %v", ms, tc.wantWaitMs, row)
				}
			} else if ms > 2000 {
				t.Errorf("waited_ms %v says the whole patience, though the environment said nothing: %v", ms, row)
			}
		})
	}
}
