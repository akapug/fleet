package fabclient

import (
	"math"
	"net"
	"os"
	"path/filepath"
	"reflect"
	"strconv"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
)

func TestHardeningMaintDMRejectsOptionInjectionAndDashHosts(t *testing.T) {
	binDir := t.TempDir()
	marker := filepath.Join(binDir, "fleetc-ran.txt")
	fakeFleetc := filepath.Join(binDir, "fleetc")
	script := "#!/bin/sh\nprintf '%s\\n' \"$*\" > \"" + marker + "\"\nexit 0\n"
	if err := os.WriteFile(fakeFleetc, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", binDir)

	for _, badSeat := range []string{"", "--socket=/tmp/test-sock", "-h", "alice bob", "alice\nbob"} {
		if err := maintenanceDM(badSeat, "hello"); err == nil {
			t.Fatalf("maintenanceDM(%q) succeeded, want validation error", badSeat)
		}
		if _, err := os.Stat(marker); err == nil {
			t.Fatalf("maintenanceDM(%q) executed fleetc despite invalid seat", badSeat)
		}
	}

	rootDir := filepath.Join(t.TempDir(), "client-root")
	var mu sync.Mutex
	var actions []string
	var holdCalls int
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "node.maintenance":
			action := fabd.Str(req["action"])
			mu.Lock()
			actions = append(actions, action)
			mu.Unlock()
			if action == "ask" {
				return map[string]any{
					"ok":             true,
					"held":           true,
					"already_holder": false,
					"requester":      "alice",
					"token":          "tok-1",
					"holders": []any{
						map[string]any{"name": "--socket=/tmp/test-sock", "principal": "p1"},
					},
				}, true
			}
			return map[string]any{"ok": true, "recorded": true}, true
		case "admin.node.hold":
			mu.Lock()
			holdCalls++
			mu.Unlock()
			return map[string]any{"ok": true, "host": req["host"]}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
		}
	})

	// Leading-dash host/target in maint actions must fail before contacting fabd or fleetc.
	for _, args := range [][]string{
		{"maint", "deny", "node-a", "--evil", "--client-root", rootDir},
		{"maint", "share", "node-a", "-evil", "2", "--client-root", rootDir},
		{"maint", "ask", "--evil", "--client-root", rootDir},
		{"maint", "sync", "-evil", "--client-root", rootDir},
	} {
		code, _, stderr := captureRun(args)
		if code == 0 || stderr == "" {
			t.Fatalf("%v: exit=%d stderr=%q, want non-zero", args, code, stderr)
		}
	}
	mu.Lock()
	if len(actions) != 0 {
		t.Fatalf("invalid maint action args sent RPCs: %v", actions)
	}
	mu.Unlock()

	// Server-supplied holder name starting with '-' must not invoke fleetc or record an ask.
	code, _, stderr := captureRun([]string{"maint", "ask", "node-a", "--client-root", rootDir})
	if code == 0 || stderr == "" {
		t.Fatalf("maint ask with dash holder: exit=%d stderr=%q, want non-zero", code, stderr)
	}
	if _, err := os.Stat(marker); err == nil {
		t.Fatalf("maint ask executed fleetc for dash-prefixed holder")
	}
	mu.Lock()
	if !reflect.DeepEqual(actions, []string{"ask"}) {
		t.Fatalf("maint ask actions = %v, want only [ask] (no record)", actions)
	}
	mu.Unlock()

	// Single-dash host and malformed `clear clear` must fail before contacting fabd.
	for _, args := range [][]string{
		{"maint", "-x", "clear", "--client-root", rootDir},
		{"maint", "clear", "-x", "--client-root", rootDir},
		{"maint", "clear", "clear", "--client-root", rootDir},
		{"maint", "-x", "2", "--client-root", rootDir},
	} {
		c, _, errOut := captureRun(args)
		if c == 0 || errOut == "" {
			t.Fatalf("%v: exit=%d stderr=%q, want non-zero", args, c, errOut)
		}
	}
	mu.Lock()
	if holdCalls != 0 {
		t.Fatalf("invalid maint host args sent %d admin.node.hold RPCs, want 0", holdCalls)
	}
	mu.Unlock()

	// Regression guard: negative hours still produces ExitRefused with the HOURS message.
	code, _, stderr = captureRun([]string{"maint", "node-a", "-2", "--client-root", rootDir})
	if code != fabd.ExitRefused || !strings.Contains(stderr, "HOURS must be a positive integer") {
		t.Fatalf("maint node-a -2: exit=%d stderr=%q, want ExitRefused", code, stderr)
	}
}

func TestHardeningMaintHoursFallbackDoesNotOverflow(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] == "admin.node.hold" {
			return map[string]any{"ok": true, "host": req["host"]}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
	})

	// 3_000_000 hours exceeds math.MaxInt64 / time.Hour (2_562_047) and overflows time.Duration.
	code, stdout, stderr := captureRun([]string{"maint", "node-a", "3000000", "long-window", "--client-root", rootDir})
	if code != 0 || stderr != "" {
		t.Fatalf("maint 3000000h: exit=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	const prefix = "(until "
	start := strings.Index(stdout, prefix)
	if start < 0 {
		t.Fatalf("missing until timestamp in stdout: %q", stdout)
	}
	rest := stdout[start+len(prefix):]
	end := strings.Index(rest, ")")
	if end < 0 {
		t.Fatalf("unterminated until timestamp in stdout: %q", stdout)
	}
	fields := strings.Fields(rest[:end])
	if len(fields) == 0 {
		t.Fatalf("empty until timestamp in stdout: %q", stdout)
	}
	year, err := strconv.Atoi(fields[len(fields)-1])
	if err != nil {
		t.Fatalf("parse year from %q: %v", rest[:end], err)
	}
	if year <= time.Now().Year() {
		t.Fatalf("maint 3000000h fallback wrapped into past year %d (stdout=%q)", year, stdout)
	}
}

func TestHardeningGCExitCodeNeverWrapsMod256ToZero(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	var mu sync.Mutex
	serverExit := 0
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] == "node.gc" {
			mu.Lock()
			ec := serverExit
			mu.Unlock()
			return map[string]any{"ok": true, "report": "gc ran\n", "exit_code": ec}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
	})

	for _, tc := range []struct {
		serverCode int
		wantCode   int
	}{
		{0, 0},
		{4, 4},
		{255, 255},
		{256, 1},
		{512, 1},
		{-1, 1},
		{-256, 1},
	} {
		mu.Lock()
		serverExit = tc.serverCode
		mu.Unlock()
		got, _, stderr := captureRun([]string{"gc", "--client-root", rootDir, "node-b"})
		if got != tc.wantCode || stderr != "" {
			t.Fatalf("gc exit_code=%d: got %d (stderr=%q), want %d", tc.serverCode, got, stderr, tc.wantCode)
		}
	}
}

func TestHardeningTakeFlagAndHasFlagRespectDoubleDashAndDuplicates(t *testing.T) {
	val, found, rest, err := takeFlag([]string{"node-a", "--", "--hours", "9"}, "--hours")
	if err != nil || found || val != "" {
		t.Fatalf("takeFlag past --: val=%q found=%v err=%v, want not found", val, found, err)
	}
	want := []string{"node-a", "--", "--hours", "9"}
	if !reflect.DeepEqual(rest, want) {
		t.Fatalf("takeFlag past -- rest=%v, want %v", rest, want)
	}

	val, found, rest, err = takeFlag([]string{"node-a", "--", "--hours=9"}, "--hours")
	if err != nil || found || val != "" || !reflect.DeepEqual(rest, []string{"node-a", "--", "--hours=9"}) {
		t.Fatalf("takeFlag= past --: val=%q found=%v rest=%v err=%v", val, found, rest, err)
	}

	has, rest := hasFlag([]string{"node-a", "--", "--own-connection"}, "--own-connection")
	if has || !reflect.DeepEqual(rest, []string{"node-a", "--", "--own-connection"}) {
		t.Fatalf("hasFlag past --: has=%v rest=%v, want false and untouched", has, rest)
	}

	has, rest = hasFlag([]string{"--own-connection", "node-a", "--own-connection"}, "--own-connection")
	if !has || !reflect.DeepEqual(rest, []string{"node-a"}) {
		t.Fatalf("hasFlag duplicate: has=%v rest=%v, want true and [node-a]", has, rest)
	}
}

func TestHardeningFloatFormattingGuardsNaNInfAndInt64Overflow(t *testing.T) {
	if got := fabd.GBWord(map[string]any{"mem_free_mb": math.NaN()}, "mem_free_mb"); got != "-" {
		t.Fatalf("gbWord(NaN) = %q, want -", got)
	}
	if got := fabd.GBWord(map[string]any{"mem_free_mb": math.Inf(1)}, "mem_free_mb"); got != "-" {
		t.Fatalf("gbWord(+Inf) = %q, want -", got)
	}
	vw := fabd.VolumeWord(map[string]any{
		"name":        "work",
		"mode":        "rw",
		"path":        "/work",
		"state":       "ok",
		"free_mb":     math.NaN(),
		"min_free_gb": math.Inf(1),
	})
	if strings.Contains(vw, "NaN") || strings.Contains(vw, "Inf") {
		t.Fatalf("volumeWord leaked non-finite float: %q", vw)
	}
}

func TestHardeningNormalizeRoutedLineRespectsFlagValuesAndCommand(t *testing.T) {
	cases := []struct {
		in   []string
		want []string
	}{
		{
			in:   []string{"build", "--strict", "--kind", "--", "make"},
			want: []string{"test", "--kind", "CARGO_BUILD", "--strict", "--kind", "--", "make"},
		},
		{
			in:   []string{"run", "echo", "--kind", "foo"},
			want: []string{"test", "--kind", "BUILD", "echo", "--kind", "foo"},
		},
		{
			in:   []string{"build", "--strict", "--", "--kind", "CUSTOM", "--", "make"},
			want: []string{"test", "--strict", "--", "--kind", "CUSTOM", "--", "make"},
		},
		{
			in:   []string{"build", "--kind=CUSTOM", "--", "make"},
			want: []string{"test", "--kind=CUSTOM", "--", "make"},
		},
	}
	for _, tc := range cases {
		got := normalizeRoutedLine(tc.in)
		if !reflect.DeepEqual(got, tc.want) {
			t.Fatalf("normalizeRoutedLine(%v) = %v, want %v", tc.in, got, tc.want)
		}
	}
}
