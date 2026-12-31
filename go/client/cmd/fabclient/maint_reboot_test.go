package fabclient

import (
	"net"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

func TestMaintRebootWireVerbs(t *testing.T) {
	rootDir := t.TempDir()
	var mu sync.Mutex
	var reqs []map[string]any
	emptyNodes := false

	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		reqs = append(reqs, req)
		isEmpty := emptyNodes
		mu.Unlock()
		switch req["op"] {
		case "node.holds":
			return map[string]any{"ok": true, "holds": []any{}, "displaced": []any{}, "read_at": 1}, true
		case "node.reboot":
			if req["action"] == "status" && isEmpty {
				return map[string]any{"ok": true, "nodes": []any{}}, true
			}
			if req["action"] == "request" && fabd.Str(req["reason"]) == "" {
				return map[string]any{
					"ok":               true,
					"host":             req["node"],
					"reboot_requested": true,
					"refused":          false,
					"line":             "reboot phase=rebooting",
				}, true
			}
			return map[string]any{
				"ok": true,
				"nodes": []any{
					map[string]any{"node": "fixture", "line": "reboot auto: current (kernel 1)"},
				},
			}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fabd.Str(req["op"])}, true
		}
	})

	// 1. Bare `fab maint` prints reboot lines beneath the holds.
	code, stdout, stderr := captureRun([]string{"maint", "--client-root", rootDir})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "no nodes under maintenance") ||
		!strings.Contains(stdout, "REBOOT fixture    reboot auto: current (kernel 1)") {
		t.Fatalf("maint: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}

	// 2. `fab maint reboot` status listing (non-empty and empty).
	code, stdout, stderr = captureRun([]string{"maint", "reboot", "--client-root", rootDir})
	if code != 0 || stderr != "" || strings.TrimSpace(stdout) != "REBOOT fixture    reboot auto: current (kernel 1)" {
		t.Fatalf("maint reboot status: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	emptyNodes = true
	mu.Unlock()
	code, stdout, stderr = captureRun([]string{"maint", "reboot", "--client-root", rootDir})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "no node is read for reboots") {
		t.Fatalf("maint reboot empty status: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	emptyNodes = false
	mu.Unlock()

	// 3. `HOST --when-idle --reason R` sends action=request, reason, and empty ack_drop list.
	code, stdout, stderr = captureRun([]string{
		"maint", "reboot", "fixture", "--when-idle", "--reason", "xe lockup", "--client-root", rootDir,
	})
	if code != 0 || stderr != "" || strings.TrimSpace(stdout) != "REBOOT fixture requested when idle: reboot auto: current (kernel 1)" {
		t.Fatalf("maint reboot request: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}

	code, stdout, stderr = captureRun([]string{
		"maint", "reboot", "fixture", "--when-idle", "--ack-drop", "kv-c0.service", "--ack-drop=bed-*", "--client-root", rootDir,
	})
	if code != 0 || stderr != "" || strings.TrimSpace(stdout) != "REBOOT fixture requested when idle: reboot phase=rebooting" {
		t.Fatalf("maint reboot request+ack: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}

	// 5. `HOST --ack-drop U1 --ack-drop U2` sends action=ack.
	code, stdout, stderr = captureRun([]string{
		"maint", "reboot", "fixture", "--ack-drop", "kv-c0.service", "--ack-drop", "bed-*", "--client-root", rootDir,
	})
	if code != 0 || stderr != "" || strings.TrimSpace(stdout) != "REBOOT fixture accepts losing kv-c0.service, bed-* at its next reboot: reboot auto: current (kernel 1)" {
		t.Fatalf("maint reboot ack: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}

	// 6. `HOST cancel` sends action=cancel.
	code, stdout, stderr = captureRun([]string{
		"maint", "reboot", "fixture", "cancel", "--client-root", rootDir,
	})
	if code != 0 || stderr != "" || strings.TrimSpace(stdout) != "REBOOT fixture request cancelled" {
		t.Fatalf("maint reboot cancel: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}

	mu.Lock()
	got := append([]map[string]any(nil), reqs...)
	mu.Unlock()
	if len(got) != 8 {
		t.Fatalf("got %d RPCs, want 8: %#v", len(got), got)
	}
	if got[0]["op"] != "node.holds" || got[1]["op"] != "node.reboot" || got[1]["action"] != "status" ||
		got[2]["action"] != "status" || got[3]["action"] != "status" {
		t.Fatalf("status RPCs unexpected: %#v", got[:4])
	}
	reqWhenIdle := got[4]
	if reqWhenIdle["op"] != "node.reboot" || reqWhenIdle["action"] != "request" ||
		reqWhenIdle["node"] != "fixture" || reqWhenIdle["reason"] != "xe lockup" {
		t.Fatalf("when-idle req = %#v", reqWhenIdle)
	}
	if emptyAcks, ok := reqWhenIdle["ack_drop"].([]any); !ok || len(emptyAcks) != 0 {
		t.Fatalf("when-idle ack_drop = %#v, want empty []any", reqWhenIdle["ack_drop"])
	}
	reqBoth := got[5]
	bothAcks, _ := reqBoth["ack_drop"].([]any)
	if reqBoth["action"] != "request" || reqBoth["node"] != "fixture" || reqBoth["reason"] != "" ||
		len(bothAcks) != 2 || bothAcks[0] != "kv-c0.service" || bothAcks[1] != "bed-*" {
		t.Fatalf("when-idle+ack req = %#v", reqBoth)
	}
	reqAck := got[6]
	ackList, _ := reqAck["ack_drop"].([]any)
	if reqAck["action"] != "ack" || reqAck["node"] != "fixture" || reqAck["reason"] != "" ||
		len(ackList) != 2 || ackList[0] != "kv-c0.service" || ackList[1] != "bed-*" {
		t.Fatalf("ack req = %#v", reqAck)
	}
	reqCancel := got[7]
	if reqCancel["op"] != "node.reboot" || reqCancel["action"] != "cancel" || reqCancel["node"] != "fixture" {
		t.Fatalf("cancel req = %#v", reqCancel)
	}
}

func TestMaintRebootRefusalShapes(t *testing.T) {
	rootDir := t.TempDir()
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["node"] == "structured-refused" {
			return map[string]any{
				"ok":      false,
				"refused": true,
				"reason":  "structured-refused: reboot refused (node.reboot_refuse_transient_listeners)",
			}, true
		}
		return map[string]any{
			"ok":     false,
			"error":  "FORBIDDEN",
			"detail": "operator required",
		}, true
	})

	code, _, stderr := captureRun([]string{"maint", "reboot", "structured-refused", "--when-idle", "--client-root", rootDir})
	if code != fabd.ExitRefused || !strings.Contains(stderr, "reboot refused (node.reboot_refuse_transient_listeners)") || strings.Contains(stderr, "None:") {
		t.Fatalf("structured refusal: code=%d stderr=%q", code, stderr)
	}

	code, _, stderr = captureRun([]string{"maint", "reboot", "legacy-refused", "--when-idle", "--client-root", rootDir})
	if code != fabd.ExitRefused || !strings.Contains(stderr, "FORBIDDEN: operator required") {
		t.Fatalf("legacy refusal: code=%d stderr=%q", code, stderr)
	}
}

func TestMaintRebootValidationAndUnknownFlags(t *testing.T) {
	rootDir := t.TempDir()
	srv := startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		t.Errorf("invalid reboot ask crossed client door: %#v", req)
		return map[string]any{"ok": false, "error": "UNEXPECTED", "detail": "should not be called"}, true
	})

	cases := [][]string{
		{"maint", "reboot", "fixture"},
		{"maint", "reboot", "a", "b"},
		{"maint", "reboot", "--when-idle"},
		{"maint", "reboot", "--reason", "xe lockup"},
		{"maint", "reboot", "--ack-drop", "kv-c0.service"},
		{"maint", "reboot", "fixture", "--reason", "x", "--ack-drop", "u"},
		{"maint", "reboot", "fixture", "--reason", "", "--ack-drop", "u"},
		{"maint", "reboot", "fixture", "cancel", "--when-idle"},
		{"maint", "reboot", "fixture", "cancel", "--reason", "x"},
		{"maint", "reboot", "fixture", "cancel", "--ack-drop", "u"},
		{"maint", "reboot", "cancel", "cancel"},
		{"maint", "reboot", "fixture", "--bogus"},
		{"maint", "reboot", "fixture", "--when-idle=1"},
		{"maint", "reboot", "fixture", "-x"},
		{"maint", "reboot", "fixture", "--when-idle", "--reason"},
		{"maint", "reboot", "fixture", "--ack-drop"},
		{"maint", "reboot", "fixture", "--ack-drop", ""},
		{"maint", "reboot", "fixture", "--ack-drop", "--when-idle"},
		{"maint", "reboot", "fixture", "--ack-drop", "bad unit"},
		{"maint", "reboot", "fixture", "--ack-drop", "dir/unit.service"},
		{"maint", "reboot", "fixture", "--ack-drop", strings.Repeat("a", 256)},
		{"maint", "reboot", "fixture", "--when-idle", "--if-reason-prefix", "p:"},
	}
	for _, argv := range cases {
		full := append(append([]string(nil), argv...), "--client-root", rootDir)
		code, _, stderr := captureRun(full)
		if code == 0 || stderr == "" {
			t.Fatalf("%v: code=%d stderr=%q, want non-zero with error message", argv, code, stderr)
		}
	}

	for _, helpArgv := range [][]string{
		{"maint", "reboot", "--help"},
		{"maint", "reboot", "help"},
	} {
		code, stdout, stderr := captureRun(helpArgv)
		if code != 0 || stderr != "" || !strings.Contains(stdout, "fab maint reboot") {
			t.Fatalf("%v: code=%d stdout=%q stderr=%q", helpArgv, code, stdout, stderr)
		}
	}

	if calls := srv.calls.Load(); calls != 0 {
		t.Fatalf("malformed or help reboot asks made %d RPCs, want 0", calls)
	}
}

func TestMaintFullFlagAndSubverbParity(t *testing.T) {
	rootDir := t.TempDir()
	var mu sync.Mutex
	var reqs []map[string]any
	srv := startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		reqs = append(reqs, req)
		mu.Unlock()
		switch req["op"] {
		case "admin.node.hold":
			if fabd.Str(req["if_reason_prefix"]) == "structured-conflict:" {
				// Structured server.rs FabError::with_details(ErrorCode::Conflict, ..., {"error_kind": "HOLD_NOT_YOURS"}) shape.
				return map[string]any{
					"ok":      false,
					"error":   "CONFLICT",
					"detail":  "n002 hold is owned by another holder (reason does not match 'structured-conflict:')",
					"details": map[string]any{"error_kind": "HOLD_NOT_YOURS", "host": "n002", "node": "n002"},
				}, true
			}
			if fabd.Str(req["if_reason_prefix"]) == "legacy-conflict:" {
				return map[string]any{
					"ok":     false,
					"error":  "HOLD_NOT_YOURS",
					"detail": "hold belongs to another reason",
				}, true
			}
			return map[string]any{"ok": true, "host": req["host"], "node": req["node"], "until": int64(1796807200)}, true
		default:
			return map[string]any{"ok": false, "error": "UNEXPECTED", "detail": fabd.Str(req["op"])}, true
		}
	})

	refusals := []struct {
		argv []string
		want int
		sub  string
	}{
		{[]string{"maint", "n", "0.5", "window"}, fabd.ExitRefused, "HOURS must be a positive integer"},
		{[]string{"maint", "n", "set", "0.5", "window"}, fabd.ExitRefused, "HOURS must be a positive integer"},
		{[]string{"maint", "n", "1.5"}, fabd.ExitRefused, "HOURS must be a positive integer"},
		{[]string{"maint", "n", "-1", "window"}, fabd.ExitRefused, "HOURS must be a positive integer"},
		{[]string{"maint", "n", "0"}, fabd.ExitRefused, "HOURS must be a positive integer"},
		{[]string{"maint", "n"}, 1, "usage: fab maint"},
		{[]string{"maint", "n", "set"}, 1, "usage: fab maint"},
		{[]string{"maint", "clear"}, 1, "usage: fab maint"},
		{[]string{"maint", "clear", "clear"}, 1, "usage: fab maint"},
		{[]string{"maint", "n", "clear", "extra"}, 1, "usage: fab maint"},
		{[]string{"maint", "n", "--hours", "1"}, 1, "unknown flag --hours"},
		{[]string{"maint", "n", "set", "--hours", "1"}, 1, "unknown flag --hours"},
		{[]string{"maint", "--bogus"}, 1, "unknown flag --bogus"},
		{[]string{"maint", "clear", "--bogus"}, 1, "unknown flag --bogus"},
		{[]string{"maint", "n", "1", "book: mine"}, 1, "a booking's"},
		{[]string{"maint", "n", "1", "book"}, 1, "a booking's"},
		{[]string{"maint", "n", "1", "book", "later"}, 1, "a booking's"},
		{[]string{"maint", "--if-reason-prefix", "p"}, 1, "requires a set or clear"},
		{[]string{"maint", "share", "n", "seat", "--if-reason-prefix", "p"}, 1, "applies only to maintenance set or clear"},
		{[]string{"maint", "ask", "n", "--if-reason-prefix", "p"}, 1, "applies only to maintenance set or clear"},
		{[]string{"maint", "deny", "n", "asker", "--if-reason-prefix", "p"}, 1, "applies only to maintenance set or clear"},
		{[]string{"maint", "sync", "n", "--if-reason-prefix", "p"}, 1, "applies only to maintenance set or clear"},
		{[]string{"maint", "started", "n", "--if-reason-prefix", "p"}, 1, "applies only to maintenance set or clear"},
		{[]string{"maint", "share", "n"}, 1, "usage:"},
		{[]string{"maint", "share", "n", "seat", "0.5"}, 1, "usage:"},
		{[]string{"maint", "share", "n", "seat", "0"}, 1, "usage:"},
		{[]string{"maint", "share", "n", "seat", "-1"}, 1, "usage:"},
		{[]string{"maint", "deny", "n"}, 1, "usage:"},
		{[]string{"maint", "deny", "n", "a", "extra"}, 1, "usage:"},
		{[]string{"maint", "ask"}, 1, "usage:"},
		{[]string{"maint", "ask", "n", "extra"}, 1, "usage:"},
		{[]string{"maint", "sync"}, 1, "usage:"},
		{[]string{"maint", "started", "n", "extra"}, 1, "usage:"},
		{[]string{"maint", "started", "--bogus"}, 1, "usage:"},
	}
	for _, tc := range refusals {
		full := append(append([]string(nil), tc.argv...), "--client-root", rootDir)
		code, _, stderr := captureRun(full)
		if code != tc.want || !strings.Contains(stderr, tc.sub) {
			t.Fatalf("%v: code=%d want %d; stderr=%q want substr %q", tc.argv, code, tc.want, stderr, tc.sub)
		}
	}
	if calls := srv.calls.Load(); calls != 0 {
		t.Fatalf("refused maint calls reached fabd (%d RPCs)", calls)
	}

	// 2. Offline help lists every maint subverb and flag.
	for _, helpArgv := range [][]string{{"maint", "--help"}, {"maint", "help"}, {"maint", "ask", "--help"}} {
		code, stdout, stderr := captureRun(helpArgv)
		if code != 0 || stderr != "" {
			t.Fatalf("%v: code=%d stderr=%q", helpArgv, code, stderr)
		}
		for _, want := range []string{"--if-reason-prefix", "--own-connection", "--project", "ask", "share", "deny", "sync", "started", "reboot"} {
			if !strings.Contains(stdout, want) {
				t.Fatalf("%v: stdout %q missing %q", helpArgv, stdout, want)
			}
		}
	}

	// 3. Default reason, `--own-connection`, `--project`, and `--` inside free-text reason after HOURS.
	code, stdout, stderr := captureRun([]string{"maint", "n001", "2", "--own-connection", "--project", "proj-a", "--client-root", rootDir})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "maintenance set: n001 for 2h") {
		t.Fatalf("maint default reason + --own-connection: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	code, stdout, stderr = captureRun([]string{"maint", "n001", "3", "kernel", "--patch", "note", "--client-root", rootDir})
	if code != 0 || stderr != "" || !strings.Contains(stdout, "maintenance set: n001 for 3h") {
		t.Fatalf("maint -- inside reason: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	gotReqs := append([]map[string]any(nil), reqs...)
	mu.Unlock()
	if len(gotReqs) != 2 || gotReqs[0]["reason"] != "intentional (operator)" || gotReqs[1]["reason"] != "kernel --patch note" {
		t.Fatalf("maint set wire reqs = %#v", gotReqs)
	}

	// 4. Both structured CONFLICT(details.error_kind=HOLD_NOT_YOURS) and legacy HOLD_NOT_YOURS exit 3 with "unchanged".
	for _, pfx := range []string{"structured-conflict:", "legacy-conflict:"} {
		code, _, stderr = captureRun([]string{"maint", "n002", "clear", "--if-reason-prefix", pfx, "--client-root", rootDir})
		if code != 3 || !strings.Contains(stderr, "unchanged") {
			t.Fatalf("HOLD_NOT_YOURS (%s): code=%d want 3; stderr=%q", pfx, code, stderr)
		}
		code, _, stderr = captureRun([]string{"maint", "n002", "1", "window", "--if-reason-prefix", pfx, "--client-root", rootDir})
		if code != 3 || !strings.Contains(stderr, "unchanged") {
			t.Fatalf("set HOLD_NOT_YOURS (%s): code=%d want 3; stderr=%q", pfx, code, stderr)
		}
	}
}

// `fab maint reboot` answers with the policy fabd reads for it: which boxes may restart, which are report only, the
// windows, the defers and the limits. A fabd with no policy to give leaves the list as it was.
func TestMaintRebootAnswersThePolicyItReads(t *testing.T) {
	const policyLine = "POLICY auto=box-a=2026-12-20; report=box-b; windows=06:00-14:00 America/Los_Angeles; defer paths=/run/fab-reboot-hold,~/.fab-reboot-hold; defer procs=none; drain<=3600s; back<=900s"
	rootDir := t.TempDir()
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] != "node.reboot" || req["action"] != "status" {
			return map[string]any{"ok": false, "error": "UNEXPECTED"}, true
		}
		return map[string]any{"ok": true, "read_at": 1, "nodes": []any{map[string]any{"node": "box-a", "line": "reboot auto: needs none (kernel 7)"}},
			"policy": map[string]any{"read": "ok", "line": policyLine}}, true
	})

	code, stdout, stderr := captureRun([]string{"maint", "reboot", "--client-root", rootDir})
	if code != 0 || stderr != "" {
		t.Fatalf("maint reboot: code=%d stderr=%q", code, stderr)
	}
	if !strings.Contains(stdout, "REBOOT box-a") {
		t.Fatalf("the box list is gone: %q", stdout)
	}
	if !strings.Contains(stdout, policyLine) {
		t.Fatalf("the answer says nothing of the policy it reads: %q", stdout)
	}
	if i, j := strings.Index(stdout, "REBOOT box-a"), strings.Index(stdout, policyLine); i > j {
		t.Fatalf("the policy stands before the boxes it is read for: %q", stdout)
	}

	// The same, with no node read: the policy is what fabd reads, whatever the boxes say.
	rootDir = t.TempDir()
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, _ map[string]any) (map[string]any, bool) {
		return map[string]any{"ok": true, "read_at": 1, "nodes": []any{}, "policy": map[string]any{"read": "ok", "line": policyLine}}, true
	})
	code, stdout, stderr = captureRun([]string{"maint", "reboot", "--client-root", rootDir})
	if code != 0 || stderr != "" || !strings.Contains(stdout, policyLine) || !strings.Contains(stdout, "no node is read for reboots") {
		t.Fatalf("maint reboot, no node: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}

	// A fabd that gives no policy leaves the list as it was.
	rootDir = t.TempDir()
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, _ map[string]any) (map[string]any, bool) {
		return map[string]any{"ok": true, "read_at": 1, "nodes": []any{map[string]any{"node": "box-a", "line": "reboot report: needs none (kernel 7)"}}, "policy": nil}, true
	})
	code, stdout, stderr = captureRun([]string{"maint", "reboot", "--client-root", rootDir})
	if code != 0 || stderr != "" || strings.TrimSpace(stdout) != "REBOOT box-a      reboot report: needs none (kernel 7)" {
		t.Fatalf("a fabd with no policy: code=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
}
