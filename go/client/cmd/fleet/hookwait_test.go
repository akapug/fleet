package main

import (
	"encoding/json"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"strconv"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/sock"
)

// A fleetd restart is seconds with no socket, or a socket nobody listens on,
// or a connection dropped before the hello. A hook dialing then waits inside
// its own --timeout and is answered, saying so on one stderr line, and exits 0.

const answered = "{\"hookSpecificOutput\":{\"additionalContext\":\"x\"}}"

// runDir is a state root fleetd has served and does not answer from now: the
// shape a restart leaves, store file and all. A root holding no store is no
// estate at all, and a miss there fails at once (client/internal/sock/wait.go
// `Restarting`).
func runDir(t *testing.T) (state, sockPath string) {
	t.Helper()
	state = t.TempDir()
	sockPath = filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, "state.sqlite3"), []byte("store"), 0o600); err != nil {
		t.Fatal(err)
	}
	// A live fleetd's published holds, none held (holds_test.go), so a miss is today's one line.
	if err := os.WriteFile(filepath.Join(state, holdsFile), []byte(`{"format":"`+holdsFormat+`","holds":[],"undecided":[]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	return state, sockPath
}

// startLater serves "answer" on state after delay; stop waits for it.
func startLater(t *testing.T, state string, delay time.Duration, before func()) (stop func()) {
	t.Helper()
	ready := make(chan func(), 1)
	go func() {
		time.Sleep(delay)
		if before != nil {
			before()
		}
		_, stop := fakeFleetd(t, state, "answer")
		ready <- stop
	}()
	return func() { (<-ready)() }
}

func assertWaitedAnswer(t *testing.T, out, errOut string, rc int, took, atLeast time.Duration) {
	t.Helper()
	if rc != 0 || out != answered {
		t.Fatalf("rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	if !strings.HasPrefix(errOut, "fleetc: fleetd answered after ") || strings.Count(errOut, "\n") != 1 {
		t.Fatalf("wait line: %q", errOut)
	}
	if took < atLeast {
		t.Fatalf("answered in %v, before the socket existed at %v", took, atLeast)
	}
}

func TestHookWaitsForSocketThatAppearsAfter300ms(t *testing.T) {
	state, sockPath := runDir(t)
	// A socket file nobody listens on first (connection refused), as a killed fleetd leaves it.
	stale, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatal(err)
	}
	stale.(*net.UnixListener).SetUnlinkOnClose(false)
	stale.Close()
	stop := startLater(t, state, 300*time.Millisecond, func() { os.Remove(sockPath) })
	began := time.Now()
	out, errOut, rc := runCLI(t, hookStdin, "hook", "--sock", sockPath, "--timeout", "8000", "--hello", "2000")
	took := time.Since(began)
	stop()
	assertWaitedAnswer(t, out, errOut, rc, took, 300*time.Millisecond)
	if _, err := os.Stat(filepath.Join(state, "hooks-unanswered.jsonl")); !os.IsNotExist(err) {
		t.Fatalf("an answered wait wrote a counter row (stat err %v)", err)
	}
}

func TestHookWaitsForSocketThatAppearsAfter3s(t *testing.T) {
	state, sockPath := runDir(t)
	t.Setenv(restartWaitEnv, "8000")
	stop := startLater(t, state, 3*time.Second, nil)
	began := time.Now()
	out, errOut, rc := runCLI(t, hookStdin, "hook", "--sock", sockPath, "--timeout", "8000", "--hello", "2000")
	took := time.Since(began)
	stop()
	assertWaitedAnswer(t, out, errOut, rc, took, 3*time.Second)
}

func TestHookRetriesAConnectionDroppedBeforeHello(t *testing.T) {
	state, _ := runDir(t)
	sockPath, stop := fakeFleetd(t, state, "dropfirst")
	out, errOut, rc := runCLI(t, hookStdin, "hook", "--sock", sockPath, "--timeout", "2000")
	stop()
	if rc != 0 || out != answered || !strings.HasPrefix(errOut, "fleetc: fleetd answered after ") {
		t.Fatalf("rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
}

// A socket that never comes fails at the patience with today's line, counts
// the miss as today, and holds the next call from waiting on a fleetd that is gone.
func TestHookSocketThatNeverAppearsFailsAtPatience(t *testing.T) {
	state, sockPath := runDir(t)
	began := time.Now()
	out, errOut, rc := runCLI(t, hookStdin, "hook", "--sock", sockPath, "--timeout", "1000")
	took := time.Since(began)
	if !isUnread("UserPromptSubmit", out, errOut, rc) {
		t.Fatalf("rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	if took < time.Second || took > 4*time.Second {
		t.Fatalf("gave up after %v, patience 1s", took)
	}
	rows := counterRows(t, state)
	if len(rows) != 1 || rows[0]["why"] != "dial_failed" {
		t.Fatalf("counter: %v", rows)
	}

	// The hold: the next miss is at once, the same answer.
	began = time.Now()
	out2, err2, rc2 := runCLI(t, hookStdin, "hook", "--sock", sockPath, "--timeout", "1000")
	if took := time.Since(began); !isUnread("UserPromptSubmit", out2, err2, rc2) || took > 900*time.Millisecond {
		t.Fatalf("held miss: rc=%d stderr=%q took=%v", rc2, err2, took)
	}

	// With the hold off the call waits again.
	cmd := exec.Command(os.Args[0], "-test.run=TestHelperProcess", "--", "hook", "--sock", sockPath, "--timeout", "1000")
	cmd.Env = append(os.Environ(), "FLEETC_HELPER=1", dialDownEnv+"=0")
	cmd.Stdin = strings.NewReader(hookStdin)
	began = time.Now()
	_ = cmd.Run()
	if took := time.Since(began); took < time.Second {
		t.Fatalf("hold off, still at once: %v", took)
	}
}

// A restart with no socket waits out the restart bound, then answers unread:
// exit 0, one line saying so, one counter line.
func TestHookMissingSocketFailsOpenQuietly(t *testing.T) {
	state, sockPath := runDir(t)
	t.Setenv("FLEET_HOOK_RESTART_WAIT_MS", "250")
	began := time.Now()
	out, errOut, rc := runCLI(t, hookStdin, "hook", "--sock", sockPath, "--timeout", "8000")
	took := time.Since(began)
	if !isUnread("UserPromptSubmit", out, errOut, rc) {
		t.Fatalf("pane error: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	if took < 250*time.Millisecond || took > 2*time.Second {
		t.Fatalf("waited %v, bound 250ms", took)
	}
	rows := counterRows(t, state)
	if len(rows) != 1 || rows[0]["why"] != "dial_failed" {
		t.Fatalf("log: %v", rows)
	}
}

// hook_deadline is a late body, not a refusal. It is unread, not a pane error.
func TestHookDeadlineIsNotAPaneError(t *testing.T) {
	state := t.TempDir()
	sockPath, stop := fakeFleetd(t, state, "detail")
	defer stop()
	out, errOut, rc := runCLI(t, hookStdin, "hook", "--sock", sockPath, "--timeout", "2000")
	if !isUnread("UserPromptSubmit", out, errOut, rc) {
		t.Fatalf("pane error: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	rows := counterRows(t, state)
	if len(rows) != 1 || rows[0]["why"] != "hook_deadline" || rows[0]["detail"] != "Stop past 20s" {
		t.Fatalf("log: %v", rows)
	}
}

// A missing run directory is no restart: nothing to wait for.
func TestHookMissingRunDirFailsAtOnce(t *testing.T) {
	sockPath := filepath.Join(t.TempDir(), "gone", "run", "fleetd.sock")
	began := time.Now()
	_, _, rc := runCLI(t, hookStdin, "hook", "--sock", sockPath, "--timeout", "5000")
	if took := time.Since(began); rc != 1 || took > 2*time.Second {
		t.Fatalf("rc=%d took=%v", rc, took)
	}
}

func TestHookMissExitCodeContract(t *testing.T) {
	// No estate: a root no fleetd served. The dial fails at once and the miss
	// is loud (exit 1), not a restart's quiet exit 0.
	state := t.TempDir()
	sockPath := filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, holdsFile), []byte(`{"format":"`+holdsFormat+`","holds":[],"undecided":[]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	began := time.Now()
	out, errOut, rc := runCLI(t, hookStdin, "hook", "--sock", sockPath, "--timeout", "2000")
	took := time.Since(began)
	if rc != 1 || out != "" || !strings.HasPrefix(errOut, "fleetc: dial ") {
		t.Fatalf("storeless miss: rc=%d stdout=%q stderr=%q; want the non-blocking exit 1", rc, out, errOut)
	}
	if took > 500*time.Millisecond {
		t.Fatalf("storeless miss took %v; the dial must fail at once, not spend the deadline", took)
	}
	if rows := counterRows(t, state); len(rows) != 1 || rows[0]["why"] != "dial_failed" {
		t.Fatalf("storeless miss counter: %v", rows)
	}

	// A served estate, socket gone: the restart window. Unread, exit 0.
	served, servedSock := runDir(t)
	t.Setenv(restartWaitEnv, "200")
	out, errOut, rc = runCLI(t, hookStdin, "hook", "--sock", servedSock, "--timeout", "8000")
	if !isUnread("UserPromptSubmit", out, errOut, rc) {
		t.Fatalf("restart-window miss: rc=%d stdout=%q stderr=%q; want the unread exit 0", rc, out, errOut)
	}
	if rows := counterRows(t, served); len(rows) != 1 || rows[0]["why"] != "dial_failed" {
		t.Fatalf("restart-window miss counter: %v", rows)
	}
}

const phaseFile = "serve-phase.json"

func bootAndTick(t *testing.T) (string, int) {
	t.Helper()
	if runtime.GOOS != "linux" {
		t.Skip("linux /proc phase records")
	}
	raw, err := os.ReadFile("/proc/sys/kernel/random/boot_id")
	if err != nil {
		t.Fatal(err)
	}
	stat, err := os.ReadFile("/proc/self/stat")
	if err != nil {
		t.Fatal(err)
	}
	end := strings.LastIndex(string(stat), ")")
	if end < 0 {
		t.Fatal("no comm in /proc/self/stat")
	}
	fields := strings.Fields(string(stat)[end+1:])
	ticks, err := strconv.Atoi(fields[19])
	if err != nil {
		t.Fatal(err)
	}
	return strings.TrimSpace(string(raw)), ticks
}

func writePhase(t *testing.T, state, phase string, pid, ticks int) {
	t.Helper()
	boot, _ := bootAndTick(t)
	raw, err := json.Marshal(map[string]any{"pid": pid, "boot_id": boot, "start_ticks": ticks, "phase": phase, "since": 0})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, phaseFile), raw, 0o600); err != nil {
		t.Fatal(err)
	}
}

func selfPhase(t *testing.T, state, phase string) {
	t.Helper()
	_, ticks := bootAndTick(t)
	writePhase(t, state, phase, os.Getpid(), ticks)
}

// silentFront listens and admits every dial without answering: the managed
// socket across a flip, or a front that took the connection and stalled.
func silentFront(t *testing.T, sockPath string) (stop func()) {
	t.Helper()
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	done := make(chan struct{})
	go func() {
		defer close(done)
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) { <-make(chan struct{}); c.Close() }(conn)
		}
	}()
	return func() { ln.Close(); <-done }
}

func TestHookWaitsOutAFrontsStartWindowAndIsAnswered(t *testing.T) {
	state, sockPath := runDir(t)
	selfPhase(t, state, "starting")
	if !sock.Starting(sockPath) {
		t.Fatal("the record did not read back as a start")
	}
	stop := startLater(t, state, 1200*time.Millisecond, nil)
	defer stop()
	began := time.Now()
	// 400 ms of hello: the first dial is admitted with nobody answering and
	// spends it, and the wait still lands on the resident's answer.
	_, errOut, rc := runCLI(t, hookStdin, "hook", "--sock", sockPath, "--timeout", "8000", "--hello", "400")
	took := time.Since(began)
	if rc != 0 || !strings.HasPrefix(errOut, "fleetc: fleetd answered after ") {
		t.Fatalf("rc=%d stderr=%q; want the answered wait", rc, errOut)
	}
	if took < 1200*time.Millisecond {
		t.Fatalf("answered in %v, before the front served at 1.2s", took)
	}
	if _, err := os.Stat(filepath.Join(state, "hooks-unanswered.jsonl")); !os.IsNotExist(err) {
		t.Fatalf("an answered start-window wait wrote a counter row (stat err %v)", err)
	}
}

// The negative half, and the one that matters: a front that is genuinely gone still answers inside the caller's
// own deadline.
func TestHookDoesNotWaitOutAReadyFrontThatStalls(t *testing.T) {
	state, sockPath := runDir(t)
	selfPhase(t, state, "ready")
	t.Setenv(stopWaitEnv, "48000") // the time a planned stop may use is not a hung server's
	if sock.Starting(sockPath) {
		t.Fatal("a resident that says ready read back as starting")
	}
	stop := silentFront(t, sockPath)
	defer stop()
	began := time.Now()
	out, errOut, rc := runCLI(t, hookStdin, "hook", "--sock", sockPath, "--timeout", "2000", "--hello", "300")
	took := time.Since(began)
	if !isUnread("UserPromptSubmit", out, errOut, rc) {
		t.Fatalf("stalled front: rc=%d stdout=%q stderr=%q; want the unread answer, exit 0", rc, out, errOut)
	}
	if took > 1500*time.Millisecond {
		t.Fatalf("took %v against a front that says ready; want one hello deadline, not the restart patience", took)
	}
	rows := counterRows(t, state)
	if len(rows) != 1 || rows[0]["why"] != "dial_failed" {
		t.Fatalf("counter: %v", rows)
	}
}

// A record left by a front this boot replaced is no live resident: the wait is
// taken, and it is bounded by its own patience, never by the record.
func TestHookIgnoresAPhaseRecordWhoseWriterIsGone(t *testing.T) {
	if runtime.GOOS != "linux" {
		t.Skip("linux /proc phase records")
	}
	state, sockPath := runDir(t)
	t.Setenv(restartWaitEnv, "250")
	t.Setenv(stopWaitEnv, "48000") // nor a dead one's
	cmd := exec.Command("/bin/true")
	if err := cmd.Run(); err != nil {
		t.Fatal(err)
	}
	boot := ""
	if raw, err := os.ReadFile("/proc/sys/kernel/random/boot_id"); err == nil {
		boot = strings.TrimSpace(string(raw))
	}
	raw, _ := json.Marshal(map[string]any{"pid": cmd.Process.Pid, "boot_id": boot, "start_ticks": 1, "phase": "ready"})
	if err := os.WriteFile(filepath.Join(state, phaseFile), raw, 0o600); err != nil {
		t.Fatal(err)
	}
	stop := silentFront(t, sockPath)
	defer stop()
	began := time.Now()
	out, errOut, rc := runCLI(t, hookStdin, "hook", "--sock", sockPath, "--timeout", "8000", "--hello", "300")
	took := time.Since(began)
	if !isUnread("UserPromptSubmit", out, errOut, rc) {
		t.Fatalf("dead writer's record: rc=%d stdout=%q stderr=%q; want the unread answer", rc, out, errOut)
	}
	if took < 250*time.Millisecond || took > 2*time.Second {
		t.Fatalf("waited %v; want the 250ms patience and not the record", took)
	}
	if rows := counterRows(t, state); len(rows) != 1 || rows[0]["why"] != "dial_failed" {
		t.Fatalf("counter: %v", rows)
	}
}

func TestHookWaitsOutAPlannedStop(t *testing.T) {
	boot, _ := bootAndTick(t)
	for name, tc := range map[string]struct {
		phase, asked string
		age          time.Duration
		waits        bool
	}{
		"stopped":  {"stopping", "terminate", 0, true},
		"started":  {"stopping", "start", 0, true},
		"long ago": {"stopping", "terminate", 2 * time.Minute, false},
		"killed":   {"ready", "", 0, false},
	} {
		t.Run(name, func(t *testing.T) {
			state, sockPath := runDir(t)
			raw, err := json.Marshal(map[string]any{"pid": 4194305, "boot_id": boot, "start_ticks": 1, "phase": tc.phase,
				"asked": tc.asked, "since": float64(time.Now().Add(-tc.age).UnixMilli()) / 1000})
			if err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(state, phaseFile), raw, 0o600); err != nil {
				t.Fatal(err)
			}
			sock.MarkDown(sockPath) // an earlier call gave up
			stop := startLater(t, state, 2500*time.Millisecond, nil)
			began := time.Now()
			out, errOut, rc := runCLIEnv(t, []string{restartWaitEnv + "=300", stopWaitEnv + "=20000"}, hookStdin,
				"hook", "--sock", sockPath, "--timeout", "1500", "--hello", "1000")
			took := time.Since(began)
			stop()
			if tc.waits {
				assertWaitedAnswer(t, out, errOut, rc, took, 2*time.Second)
			} else if !isUnread("UserPromptSubmit", out, errOut, rc) || took > 1500*time.Millisecond {
				t.Fatalf("rc=%d stdout=%q stderr=%q took=%v; want today's unread answer at once", rc, out, errOut, took)
			}
		})
	}
}

func TestHookHealthyCallNeverReadsThePhaseRecord(t *testing.T) {
	tracer, err := exec.LookPath("strace")
	if err != nil {
		t.Skip("strace is needed to count the call's file opens")
	}
	state, _ := runDir(t)
	sockPath, stop := fakeFleetd(t, state, "answer")
	defer stop()
	// A live "starting" record is planted so the old eager read would have
	// found it: the point is that the answered call never looks.
	selfPhase(t, state, "starting")
	trace := filepath.Join(t.TempDir(), "opens")
	cmd := exec.Command(tracer, "-f", "-qq", "-e", "trace=open,openat,openat2", "-o", trace, "--",
		os.Args[0], "-test.run=TestHelperProcess", "--",
		"hook", "--sock", sockPath, "--timeout", "2000")
	cmd.Env = append(os.Environ(), "FLEETC_HELPER=1")
	cmd.Stdin = strings.NewReader(hookStdin)
	outBytes, err := cmd.Output()
	if err != nil {
		t.Fatalf("hook call: %v", err)
	}
	if string(outBytes) != answered {
		t.Fatalf("stdout %q, want the fake front's answer", outBytes)
	}
	raw, err := os.ReadFile(trace)
	if err != nil {
		t.Fatal(err)
	}
	pidStat := regexp.MustCompile(`/proc/[0-9]+/stat`)
	for _, line := range strings.Split(string(raw), "\n") {
		if strings.Contains(line, phaseFile) || strings.Contains(line, "boot_id") || pidStat.MatchString(line) {
			t.Fatalf("a healthy call opened the phase record's files:\n%s", line)
		}
	}
}

// The other half of the same contract: when the dial does fail, the phase
// record is read and a declared start still gets the caller's whole
// --timeout (the behavior the eager read existed for).
func TestHookStartWindowStillReadsThePhaseRecord(t *testing.T) {
	tracer, err := exec.LookPath("strace")
	if err != nil {
		t.Skip("strace is needed to count the call's file opens")
	}
	state, _ := runDir(t)
	sockPath := filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, holdsFile), []byte(`{"format":"`+holdsFormat+`","holds":[],"undecided":[]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	selfPhase(t, state, "starting")
	// The restart wait alone would give up at 400 ms; the declared start
	// extends the wait to the caller's --timeout, so the call reads the record
	// and waits past it before answering unread.
	t.Setenv(restartWaitEnv, "400")
	trace := filepath.Join(t.TempDir(), "opens")
	cmd := exec.Command(tracer, "-f", "-qq", "-e", "trace=open,openat,openat2", "-o", trace, "--",
		os.Args[0], "-test.run=TestHelperProcess", "--",
		"hook", "--sock", sockPath, "--timeout", "2000", "--hello", "200")
	cmd.Env = append(os.Environ(), "FLEETC_HELPER=1")
	cmd.Stdin = strings.NewReader(hookStdin)
	began := time.Now()
	_ = cmd.Run() // the socket never comes: the call is unread either way
	if took := time.Since(began); took < 1500*time.Millisecond {
		t.Fatalf("a declared start gave up at %v, inside the restart wait; want the wait out to --timeout", took)
	}
	raw, err := os.ReadFile(trace)
	if err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(string(raw), phaseFile) {
		t.Fatalf("a failed dial never read the phase record the start-window wait needs:\n%s", raw)
	}
}
