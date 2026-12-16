package main

import (
	"bytes"
	"encoding/base64"
	"fmt"
	"net"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/akapug/fleet-gen5/go/fabclient"
)

// GAP-4 tooth: exitForErr formats *fabclient.Refused with the gen3 "fab: REFUSED <CODE>: <detail>"
// prefix and returns ExitRefused (2).
func TestGap4ExitForErrFormatsRefusedPrefix(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "job.get":
			return map[string]any{"ok": false, "error": "PAYLOAD_CONFLICT", "detail": "key already used"}, true
		case "node.list":
			return map[string]any{"ok": false, "error": "DENIED", "detail": "no node.list grant"}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	code, stdout, stderr := captureRun([]string{"job", "get", "--client-root", rootDir, "job_refused_1"})
	if code != fabclient.ExitRefused {
		t.Fatalf("job get refusal exit = %d, want %d; stderr=%q", code, fabclient.ExitRefused, stderr)
	}
	if stdout != "" {
		t.Fatalf("job get refusal stdout = %q, want empty", stdout)
	}
	if strings.TrimSpace(stderr) != "fab: REFUSED PAYLOAD_CONFLICT: key already used" {
		t.Fatalf("job get refusal stderr = %q, want %q", stderr, "fab: REFUSED PAYLOAD_CONFLICT: key already used\n")
	}

	code, _, stderr = captureRun([]string{"nodes", "--client-root", rootDir})
	if code != fabclient.ExitRefused {
		t.Fatalf("nodes refusal exit = %d, want %d; stderr=%q", code, fabclient.ExitRefused, stderr)
	}
	if strings.TrimSpace(stderr) != "fab: REFUSED DENIED: no node.list grant" {
		t.Fatalf("nodes refusal stderr = %q, want %q", stderr, "fab: REFUSED DENIED: no node.list grant\n")
	}
}

// GAP-4 tooth: cmdTest emits "fab: key <key>" before submit and formats Refused/Unreachable
// errors with gen3 cmd/fabc parity ("fab: REFUSED <CODE>: <detail> (key <key>)" and
// "fab: no answer from fabd: ...; outcome UNKNOWN, retry with --key <key>") so staging/follow.go's
// submittedNothing, heldRefusal, and Resolve(PAYLOAD_CONFLICT) classify every outcome accurately.
func TestGap4CmdTestEmitsKeyAndGen3RefusalUnknownLines(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	restore := fabclient.SetRetryDelays([]time.Duration{time.Millisecond})
	defer restore()

	repoDir, tree := initGitBranchRepo(t, "main")

	var mu sync.Mutex
	mode := "refused"
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			mu.Lock()
			cur := mode
			mu.Unlock()
			switch cur {
			case "refused":
				return map[string]any{"ok": false, "error": "DATA_HOST_TIMEOUT", "detail": "upload timed out"}, true
			case "conflict":
				return map[string]any{"ok": false, "error": "PAYLOAD_CONFLICT", "detail": "key used for another operation"}, true
			case "unreachable":
				return nil, false
			default:
				return map[string]any{
					"ok":         true,
					"job":        "job_gap4_ok",
					"project_id": "demo",
					"state":      "ACCEPTED",
					"replayed":   false,
				}, true
			}
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	const reqKey = "gen5-hold-request-0123456789abcdef0123456789abcdef"

	// 1. Refused submit prints "fab: key <key>" before "fab: REFUSED <CODE>: <detail> (key <key>)" and exits 2.
	code, _, stderr := captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--detach", "--json", "--key", reqKey, "--", "true",
	})
	if code != fabclient.ExitRefused {
		t.Fatalf("refused submit exit = %d, want %d; stderr=%q", code, fabclient.ExitRefused, stderr)
	}
	wantKeyLine := "fab: key " + reqKey + "\n"
	wantRefLine := "fab: REFUSED DATA_HOST_TIMEOUT: upload timed out (key " + reqKey + ")\n"
	keyIdx := strings.Index(stderr, wantKeyLine)
	refIdx := strings.Index(stderr, wantRefLine)
	if keyIdx < 0 || refIdx < 0 || keyIdx >= refIdx {
		t.Fatalf("refused submit stderr = %q, want %q before %q", stderr, wantKeyLine, wantRefLine)
	}

	// 2. PAYLOAD_CONFLICT refusal matches follow.go's Resolve check ("REFUSED PAYLOAD_CONFLICT").
	mu.Lock()
	mode = "conflict"
	mu.Unlock()
	code, _, stderr = captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--detach", "--json", "--key", reqKey, "--", "true",
	})
	if code != fabclient.ExitRefused {
		t.Fatalf("conflict submit exit = %d, want %d; stderr=%q", code, fabclient.ExitRefused, stderr)
	}
	if !strings.Contains(stderr, wantKeyLine) || !strings.Contains(stderr, "fab: REFUSED PAYLOAD_CONFLICT: key used for another operation (key "+reqKey+")\n") {
		t.Fatalf("conflict submit stderr = %q", stderr)
	}

	// 3. Dropped/unreachable submit prints "fab: key <key>" and the UNKNOWN retry hint and exits 94.
	mu.Lock()
	mode = "unreachable"
	mu.Unlock()
	code, _, stderr = captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--detach", "--json", "--key", reqKey, "--", "true",
	})
	if code != fabclient.UnknownExit() {
		t.Fatalf("unreachable submit exit = %d, want %d; stderr=%q", code, fabclient.UnknownExit(), stderr)
	}
	if !strings.Contains(stderr, wantKeyLine) ||
		!strings.Contains(stderr, "fab: no answer from fabd:") ||
		!strings.Contains(stderr, "outcome UNKNOWN, retry with --key "+reqKey) {
		t.Fatalf("unreachable submit stderr = %q", stderr)
	}

	// 4. Omitted --key prints the minted key notice; --quiet stays silent.
	mu.Lock()
	mode = "ok"
	mu.Unlock()
	code, stdout, stderr := captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--detach", "--json", "--", "true",
	})
	if code != 0 {
		t.Fatalf("ok minted submit exit = %d; stderr=%q", code, stderr)
	}
	if !strings.Contains(stderr, "fab: key ") || !strings.Contains(stderr, "(minted; a rerun without --key is a new job)") {
		t.Fatalf("ok minted submit stderr = %q, want minted key line", stderr)
	}
	if !strings.Contains(stdout, `"job":"job_gap4_ok"`) {
		t.Fatalf("ok minted submit stdout = %q", stdout)
	}

	code, _, stderr = captureRun([]string{
		"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--detach", "--quiet", "--key", reqKey, "--", "true",
	})
	if code != 0 || stderr != "" {
		t.Fatalf("quiet submit exit=%d stderr=%q, want 0 and empty stderr", code, stderr)
	}
}

// GAP-3 tooth: `fab job log --offset/--bytes` loops across fabd's per-page cap (DEFAULT_LOG_PAGE_BYTES)
// until bytesLimit or eof, concatenating all pages, and refuses non-advancing next <= offset.
func TestGap3JobLogMultiPageConcatAndProgressGuard(t *testing.T) {
	fullLog := string(bytes.Repeat([]byte("page-payload-line\n"), 12)) + "HOLD READY\nHOLD CHECK 1 PASS\n--- receipt\n"
	const pageCap = 64

	var mu sync.Mutex
	var offsets []int64
	stuck := false

	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] != "job.log" {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
		off := fabclient.NumInt(req["offset"])
		mu.Lock()
		offsets = append(offsets, off)
		isStuck := stuck
		mu.Unlock()
		if isStuck {
			return map[string]any{
				"ok":   true,
				"text": base64.StdEncoding.EncodeToString([]byte("non-advancing-16")),
				"next": off,
				"eof":  false,
			}, true
		}
		start := int(off)
		if start > len(fullLog) {
			start = len(fullLog)
		}
		lim := pageCap
		if reqLim, ok := fabclient.NumIntOK(req["limit"]); ok && int(reqLim) < lim {
			lim = int(reqLim)
		}
		end := start + lim
		if end > len(fullLog) {
			end = len(fullLog)
		}
		chunk := fullLog[start:end]
		return map[string]any{
			"ok":     true,
			"text":   base64.StdEncoding.EncodeToString([]byte(chunk)),
			"offset": start,
			"next":   end,
			"eof":    end >= len(fullLog),
			"size":   len(fullLog),
			"total":  len(fullLog),
		}, true
	})

	// 1. Full multi-page read via --offset 0 --bytes <len> spans >= 4 pages without truncating at pageCap.
	code, stdout, stderr := captureRun([]string{
		"job", "log", "--client-root", rootDir,
		"--offset", "0", "--bytes", fmt.Sprintf("%d", len(fullLog)), "job_mp_1",
	})
	if code != 0 || stderr != "" {
		t.Fatalf("multi-page full read: exit=%d stderr=%q", code, stderr)
	}
	if stdout != fullLog {
		t.Fatalf("multi-page full read len=%d, want %d; missing tail=%v", len(stdout), len(fullLog), !strings.Contains(stdout, "--- receipt"))
	}
	mu.Lock()
	gotOffsets := append([]int64(nil), offsets...)
	offsets = nil
	mu.Unlock()
	if len(gotOffsets) < 4 || gotOffsets[0] != 0 || gotOffsets[1] != pageCap {
		t.Fatalf("multi-page full read offsets = %v, want >= 4 advancing pages starting 0, %d, ...", gotOffsets, pageCap)
	}

	// 2. Bounded slice spanning 3 pages stops at exact --bytes limit.
	code, stdout, stderr = captureRun([]string{
		"job", "log", "--client-root", rootDir,
		"--offset", "20", "--bytes", "150", "job_mp_1",
	})
	if code != 0 || stderr != "" {
		t.Fatalf("multi-page bounded slice: exit=%d stderr=%q", code, stderr)
	}
	if stdout != fullLog[20:170] {
		t.Fatalf("multi-page bounded slice len=%d, want 150", len(stdout))
	}
	mu.Lock()
	gotOffsets = append([]int64(nil), offsets...)
	offsets = nil
	mu.Unlock()
	if len(gotOffsets) != 3 || gotOffsets[0] != 20 || gotOffsets[1] != 84 || gotOffsets[2] != 148 {
		t.Fatalf("multi-page bounded slice offsets = %v, want [20 84 148]", gotOffsets)
	}

	// 3. --offset without --bytes reads to eof across multiple pages.
	code, stdout, stderr = captureRun([]string{
		"job", "log", "--client-root", rootDir, "--offset", "50", "job_mp_1",
	})
	if code != 0 || stderr != "" || stdout != fullLog[50:] {
		t.Fatalf("multi-page to-eof: exit=%d stderr=%q len=%d want %d", code, stderr, len(stdout), len(fullLog)-50)
	}

	// 4. --bytes 0 makes zero RPCs and outputs nothing.
	mu.Lock()
	offsets = nil
	mu.Unlock()
	code, stdout, stderr = captureRun([]string{
		"job", "log", "--client-root", rootDir, "--offset", "0", "--bytes", "0", "job_mp_1",
	})
	if code != 0 || stdout != "" || stderr != "" {
		t.Fatalf("zero-byte read: exit=%d stdout=%q stderr=%q", code, stdout, stderr)
	}
	mu.Lock()
	zeroCalls := len(offsets)
	mu.Unlock()
	if zeroCalls != 0 {
		t.Fatalf("zero-byte read made %d RPCs, want 0", zeroCalls)
	}

	// 5. Non-advancing next <= offset when !eof && len(data) > 0 fails immediately instead of looping.
	mu.Lock()
	stuck = true
	offsets = nil
	mu.Unlock()
	code, _, stderr = captureRun([]string{
		"job", "log", "--client-root", rootDir, "--offset", "0", "--bytes", "100", "job_mp_stuck",
	})
	if code != 1 || !strings.Contains(stderr, "no progress") {
		t.Fatalf("non-advancing page: exit=%d stderr=%q, want exit 1 with 'no progress'", code, stderr)
	}
	mu.Lock()
	stuckCalls := len(offsets)
	mu.Unlock()
	if stuckCalls != 1 {
		t.Fatalf("non-advancing page made %d RPCs, want 1", stuckCalls)
	}
}

// Duty-3 build/run parity tooth: `fab build` normalizes internal CARGO_BUILD to wire kind BUILD
// before job.submit (synthesizing `cargo build <args...>` only when no `-- <cmd>` was supplied),
// while `fab run` sends kind BUILD with no cargo sugar.
func TestBuildAndRunKindAndCargoSugarParity(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repoDir, tree := initGitBranchRepo(t, "main")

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
			kind := fabclient.Str(req["kind"])
			if kind != "TEST" && kind != "BUILD" && kind != "LAND" {
				return map[string]any{
					"ok":     false,
					"error":  "INVALID",
					"detail": "kind must be one of TEST, BUILD, LAND",
				}, true
			}
			return map[string]any{
				"ok":         true,
				"job":        fmt.Sprintf("job_build_parity_%d", idx),
				"project_id": "demo",
				"state":      "ACCEPTED",
				"replayed":   false,
			}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	toStrings := func(v any) []string {
		raw, _ := v.([]any)
		out := make([]string, 0, len(raw))
		for _, item := range raw {
			out = append(out, fabclient.Str(item))
		}
		return out
	}

	// 1. `fab build --artifact out -- make`: sends kind "BUILD", argv ["make"], artifacts ["out"].
	code, _, stderr := captureRun([]string{
		"build", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--detach", "--quiet", "--artifact", "out", "--", "make",
	})
	if code != 0 || stderr != "" {
		t.Fatalf("fab build --artifact out -- make: exit=%d stderr=%q", code, stderr)
	}
	mu.Lock()
	if len(submits) != 1 {
		mu.Unlock()
		t.Fatalf("after build --artifact: submits=%d, want 1", len(submits))
	}
	req1 := submits[0]
	mu.Unlock()
	if got := fabclient.Str(req1["kind"]); got != "BUILD" {
		t.Fatalf("build --artifact kind = %q, want BUILD", got)
	}
	if got := toStrings(req1["argv"]); !reflect.DeepEqual(got, []string{"make"}) {
		t.Fatalf("build --artifact argv = %v, want [make]", got)
	}
	if got := toStrings(req1["artifacts"]); !reflect.DeepEqual(got, []string{"out"}) {
		t.Fatalf("build --artifact artifacts = %v, want [out]", got)
	}

	// 2. Bare `fab build --release -p fixture`: synthesizes cargo build + leftover flags, kind "BUILD".
	code, _, stderr = captureRun([]string{
		"build", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--detach", "--quiet", "--release", "-p", "fixture",
	})
	if code != 0 || stderr != "" {
		t.Fatalf("fab build --release -p fixture: exit=%d stderr=%q", code, stderr)
	}
	mu.Lock()
	if len(submits) != 2 {
		mu.Unlock()
		t.Fatalf("after bare build: submits=%d, want 2", len(submits))
	}
	req2 := submits[1]
	mu.Unlock()
	if got := fabclient.Str(req2["kind"]); got != "BUILD" {
		t.Fatalf("bare build kind = %q, want BUILD", got)
	}
	if got := toStrings(req2["argv"]); !reflect.DeepEqual(got, []string{"cargo", "build", "--release", "-p", "fixture"}) {
		t.Fatalf("bare build argv = %v, want [cargo build --release -p fixture]", got)
	}

	// 3. `fab run -- make`: sends kind "BUILD" and argv ["make"] with no cargo sugar.
	code, _, stderr = captureRun([]string{
		"run", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot",
		"--detach", "--quiet", "--", "make",
	})
	if code != 0 || stderr != "" {
		t.Fatalf("fab run -- make: exit=%d stderr=%q", code, stderr)
	}
	mu.Lock()
	if len(submits) != 3 {
		mu.Unlock()
		t.Fatalf("after fab run: submits=%d, want 3", len(submits))
	}
	req3 := submits[2]
	mu.Unlock()
	if got := fabclient.Str(req3["kind"]); got != "BUILD" {
		t.Fatalf("fab run kind = %q, want BUILD", got)
	}
	if got := toStrings(req3["argv"]); !reflect.DeepEqual(got, []string{"make"}) {
		t.Fatalf("fab run argv = %v, want [make]", got)
	}

	// 4. `fab build --release -- make` (stray flag before `--`) and `fab run --release -p fixture`
	// (no cargo sugar on run) both refuse locally without submitting.
	for _, bad := range [][]string{
		{"build", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--detach", "--release", "--", "make"},
		{"run", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--detach", "--release", "-p", "fixture"},
	} {
		code, _, stderr = captureRun(bad)
		if code != 1 || !strings.Contains(stderr, `unknown flag "--release"`) {
			t.Fatalf("%v: exit=%d stderr=%q, want exit 1 with unknown flag", bad, code, stderr)
		}
	}
	mu.Lock()
	totalSubmits := len(submits)
	mu.Unlock()
	if totalSubmits != 3 {
		t.Fatalf("refused invocations submitted jobs: total=%d, want 3", totalSubmits)
	}
}
