package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// TestHelperProcess is not a test: under FLEETC_HELPER=1 it re-runs main()
// on the argv after "--" and exits with whatever main exits. The parent
// tests exec this test binary so the REAL cli is exercised — exit codes
// and byte-exact stdout/stderr included, which is the only way to prove
// the hook NO ANSWER contract stayed byte-identical while the counter
// was added.
func TestHelperProcess(t *testing.T) {
	if os.Getenv("FLEETC_HELPER") != "1" {
		return
	}
	for i, a := range os.Args {
		if a == "--" {
			os.Args = append([]string{"fleetc"}, os.Args[i+1:]...)
			break
		}
	}
	main()
	os.Exit(0) // main returns on success paths; exit before testing prints PASS
}

// runCLI execs the test binary as the fleetc CLI and captures the real
// stdout, stderr and exit code.
func runCLI(t *testing.T, stdin string, args ...string) (stdout, stderr string, rc int) {
	t.Helper()
	return runCLIEnv(t, nil, stdin, args...)
}

// harnessMarks are the variables a hook client reads its caller's harness from (claudeHarness, judge.harness).
var harnessMarks = []string{"FLEET_AGENT_HARNESS=", "CLAUDE_CODE_SESSION_ID=", "CLAUDECODE="}

// harnessFree is env without the harness marks, so a test answers the same under any seat that runs it; a test that means
// a harness names it (runCLIEnv).
func harnessFree(env []string) []string {
	kept := env[:0:0]
	for _, kv := range env {
		marked := false
		for _, m := range harnessMarks {
			marked = marked || strings.HasPrefix(kv, m)
		}
		if !marked {
			kept = append(kept, kv)
		}
	}
	return kept
}

// runCLIEnv is runCLI with extra environment rows, after the harness marks are scrubbed.
func runCLIEnv(t *testing.T, extra []string, stdin string, args ...string) (stdout, stderr string, rc int) {
	t.Helper()
	argv := append([]string{"-test.run=TestHelperProcess", "--"}, args...)
	cmd := exec.Command(os.Args[0], argv...)
	cmd.Env = append(append(harnessFree(os.Environ()), extra...), "FLEETC_HELPER=1")
	if stdin != "" {
		cmd.Stdin = strings.NewReader(stdin)
	}
	var out, errb bytes.Buffer
	cmd.Stdout, cmd.Stderr = &out, &errb
	runErr := cmd.Run()
	rc = 0
	if ee, ok := runErr.(*exec.ExitError); ok {
		rc = ee.ExitCode()
	} else if runErr != nil {
		t.Fatalf("helper %v: %v", args, runErr)
	}
	return out.String(), errb.String(), rc
}

const hookStdin = `{"hook_event_name":"UserPromptSubmit","session_id":"t-1"}`

// isUnread says out, errOut and rc are the unread answer for event (main.go
// `unread`): exit 0, one stderr line saying fleet's state was not read, the
// same line on stdout for a context event and nothing there otherwise. Never
// an error, never a refusal.
func isUnread(event, out, errOut string, rc int) bool {
	line := unreadWord + ": fleetd gave " + unreadName(event) + " no answer in "
	if rc != 0 || !strings.HasPrefix(errOut, "fleetc: "+line) || strings.Count(errOut, "\n") != 1 {
		return false
	}
	if contextEvents[event] {
		return strings.HasPrefix(out, "[fleet] "+line) && strings.Count(out, "\n") == 1
	}
	return out == ""
}

func counterRows(t *testing.T, root string) []map[string]any {
	t.Helper()
	raw, err := os.ReadFile(filepath.Join(root, "hooks-unanswered.jsonl"))
	if err != nil {
		t.Fatalf("counter: %v", err)
	}
	var rows []map[string]any
	for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
		if line == "" {
			continue
		}
		var row map[string]any
		if err := json.Unmarshal([]byte(line), &row); err != nil {
			t.Fatalf("counter line: %v", err)
		}
		rows = append(rows, row)
	}
	return rows
}

// The three NO ANSWER exits are the only ones the counter sees, and the
// count must never change what the harness reads: empty stdout, one
// stderr line, exit 1 — the non-blocking error, never the exit-2 refusal
// — byte-identical whether the state root took the write or not.
func TestHookMissCountedContractUnchanged(t *testing.T) {
	state := t.TempDir()
	sockPath := filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o700); err != nil {
		t.Fatal(err)
	}

	// (1) dial failure: nothing listens on the socket, and the root holds no
	// store, so no fleetd ever served here. That is a miss, not a restart: the
	// non-blocking exit 1 with one stderr line (task/10251, task/11908).
	out1, err1, rc1 := runCLI(t, hookStdin,
		"hook", "--sock", sockPath, "--timeout", "500")
	if rc1 != 1 || out1 != "" || !strings.HasPrefix(err1, "fleetc: dial ") {
		t.Fatalf("dial miss: rc=%d stdout=%q stderr=%q", rc1, out1, err1)
	}
	rows := counterRows(t, state)
	if len(rows) != 1 || rows[0]["why"] != "dial_failed" ||
		rows[0]["event"] != "UserPromptSubmit" {
		t.Fatalf("counter after dial miss: %v", rows)
	}

	// The run directory gone is not a restart: nothing to wait for, and the
	// miss stays the loud one.
	os.RemoveAll(state)
	out2, err2, rc2 := runCLI(t, hookStdin,
		"hook", "--sock", sockPath, "--timeout", "500")
	if rc2 != 1 || out2 != "" || !strings.HasPrefix(err2, "fleetc: dial ") {
		t.Fatalf("gone root: rc=%d stdout=%q stderr=%q", rc2, out2, err2)
	}
}

// fakeFleetd is a minimal PROTOCOL.md peer for the paths that need more
// than a dead socket. Modes: "okfalse" answers {"ok":false,"error":...},
// "answer" answers {"ok":true,"action":...}, "close" completes the
// handshake then drops the request unanswered, "deny"/"stderronly" carry
// the hook.policy ok:true exit/stderr members, "dropfirst" closes its first
// connection before the hello and answers the rest, "detail"/"failed" carry
// ok:false detail, and "slow"/"slowlate" answer after a delay.
func fakeFleetd(t *testing.T, root, mode string) (sockPath string, stop func()) {
	t.Helper()
	sockPath = filepath.Join(root, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o700); err != nil {
		t.Fatal(err)
	}
	// A live fleetd publishes its always-hold denials (fleetd/hooks/holds.py); this one holds none (holds_test.go).
	if err := os.WriteFile(filepath.Join(root, holdsFile), []byte(`{"format":"`+holdsFormat+`","holds":[],"undecided":[]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	done := make(chan struct{})
	go func() {
		defer close(done)
		accepted := 0
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			accepted++
			if mode == "dropfirst" && accepted == 1 {
				conn.Close() // accepted, then gone before the hello: a fleetd dying mid-restart
				continue
			}
			go func(c net.Conn) {
				defer c.Close()
				var hello map[string]any
				if err := proto.ReadFrame(c, &hello); err != nil {
					return
				}
				if err := proto.WriteFrame(c, map[string]any{
					"ok": true, "proto": proto.Version, "server": "fake/0.1",
					"min_proto": 1, "max_proto": 1,
					"domain_id": "fake-domain", "challenge": "fake-challenge"}); err != nil {
					return
				}
				var req map[string]any
				if err := proto.ReadFrame(c, &req); err != nil {
					return
				}
				if mode == "close" {
					return // handshake done, request unanswered
				}
				if mode == "hang" {
					// handshake done, request held and never answered: a cold
					// front whose loop or hook threads are busy warming.
					time.Sleep(3 * time.Second)
					return
				}
				switch mode {
				case "answer", "dropfirst":
					_ = proto.WriteFrame(c, map[string]any{
						"ok": true, "action": "{\"hookSpecificOutput\":{\"additionalContext\":\"x\"}}"})
				case "deny":
					// hook.policy's deny-by-rc+stderr: an ANSWER, not a miss.
					_ = proto.WriteFrame(c, map[string]any{
						"ok": true, "action": "{\"decision\":\"block\",\"reason\":\"policy\"}",
						"exit": 2, "stderr": "denied by gate policy\n"})
				case "stderronly":
					_ = proto.WriteFrame(c, map[string]any{
						"ok": true, "action": "answer-body", "stderr": "body note\n"})
				case "detail":
					_ = proto.WriteFrame(c, map[string]any{
						"ok": false, "error": "hook_deadline", "detail": "Stop past 20s"})
				case "failed":
					_ = proto.WriteFrame(c, map[string]any{
						"ok": false, "error": "hook_failed", "rc": 1,
						"detail": "body traceback tail"})
				case "slow":
					time.Sleep(300 * time.Millisecond)
					_ = proto.WriteFrame(c, map[string]any{
						"ok": true, "action": "slow-answer"})
				case "slowlate":
					time.Sleep(2100 * time.Millisecond)
					_ = proto.WriteFrame(c, map[string]any{
						"ok": true, "action": "late-answer"})
				default: // "okfalse"
					_ = proto.WriteFrame(c, map[string]any{
						"ok": false, "error": "hook_unavailable"})
				}
			}(conn)
		}
	}()
	return sockPath, func() {
		ln.Close()
		<-done
		os.Remove(sockPath)
	}
}

func TestHookOkFalseAndCallFailedCounted(t *testing.T) {
	// (3) ok:false — the server answered NO ANSWER in-band: it had no room
	// for the call, so fleet's state is unread this call.
	state := t.TempDir()
	sockPath, stop := fakeFleetd(t, state, "okfalse")
	out, errOut, rc := runCLI(t, hookStdin,
		"hook", "--sock", sockPath, "--timeout", "2000")
	stop()
	if !isUnread("UserPromptSubmit", out, errOut, rc) {
		t.Fatalf("ok:false hook_unavailable: rc=%d stdout=%q stderr=%q; want the unread answer", rc, out, errOut)
	}
	rows := counterRows(t, state)
	if len(rows) != 1 || rows[0]["why"] != "hook_unavailable" {
		t.Fatalf("counter after ok:false: %v", rows)
	}

	// (2) call failure — handshake answered, the request never did.
	state2 := t.TempDir()
	sockPath2, stop2 := fakeFleetd(t, state2, "close")
	out2, err2, rc2 := runCLI(t, hookStdin,
		"hook", "--sock", sockPath2, "--timeout", "2000")
	stop2()
	if !isUnread("UserPromptSubmit", out2, err2, rc2) {
		t.Fatalf("call dropped by the front: rc=%d stdout=%q stderr=%q; want the unread answer", rc2, out2, err2)
	}
	rows2 := counterRows(t, state2)
	if len(rows2) != 1 || rows2[0]["why"] != "call_failed" {
		t.Fatalf("counter after call failure: %v", rows2)
	}
}

// THE 11-18 SYMPTOM (release ec9f164a3d9f's restart, 20:03-20:05Z): the front
// took the dial and said hello, then its hook threads sat behind a warm-up and
// the call's own deadline ran out. The client printed `fleetc: read: read unix
// ...: i/o timeout` and exited 1, a hook error on the seat's pane for
// PreToolUse and PostToolUse alike. A front that does not answer inside the
// deadline is unread: exit 0, the line says so, and the call goes on; the
// counter still keeps the transport's own words.
func TestHookColdFrontIsUnread(t *testing.T) {
	for _, event := range []string{"PreToolUse", "PostToolUse", "UserPromptSubmit"} {
		state := t.TempDir()
		sockPath, stop := fakeFleetd(t, state, "hang")
		began := time.Now()
		out, errOut, rc := runCLI(t, `{"hook_event_name":"`+event+`","session_id":"t-1","tool_name":"Bash"}`,
			"hook", "--sock", sockPath, "--timeout", "300", "--hello", "300")
		took := time.Since(began)
		stop()
		if !isUnread(event, out, errOut, rc) || strings.Contains(errOut, "i/o timeout") {
			t.Fatalf("%s against a front that does not answer: rc=%d stdout=%q stderr=%q; want the unread answer", event, rc, out, errOut)
		}
		if took > 2*time.Second {
			t.Fatalf("%s: answered unread after %v against a 300 ms deadline", event, took)
		}
		rows := counterRows(t, state)
		if len(rows) != 1 || rows[0]["why"] != "call_failed" || !strings.Contains(fmt.Sprint(rows[0]["detail"]), "i/o timeout") {
			t.Fatalf("%s: counter: %v", event, rows)
		}
	}
}

// capturedRequest records what the fake fleetd saw: the hello's
// extensions (a credential must not ride there) and the one
// application request the connection carried. The server goroutine
// writes and the test reads, so every access goes through the mutex.
type capturedRequest struct {
	mu       sync.Mutex
	helloExt map[string]any
	request  map[string]any
}

func (c *capturedRequest) set(helloExt, req map[string]any) {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.helloExt, c.request = helloExt, req
}

func (c *capturedRequest) snapshot() (map[string]any, map[string]any) {
	c.mu.Lock()
	defer c.mu.Unlock()
	return c.helloExt, c.request
}

// fakeFleetdAuth is the authenticated peer for the domain verbs: it
// answers the handshake, captures hello extensions and the request, and
// replies {"ok":true,"data":{"echo":true}}.
func fakeFleetdAuth(t *testing.T, root string) (sockPath string, cap *capturedRequest, stop func()) {
	t.Helper()
	sockPath = filepath.Join(root, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o700); err != nil {
		t.Fatal(err)
	}
	// A live fleetd publishes its always-hold denials (fleetd/hooks/holds.py); this one holds none (holds_test.go).
	if err := os.WriteFile(filepath.Join(root, holdsFile), []byte(`{"format":"`+holdsFormat+`","holds":[],"undecided":[]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	cap = &capturedRequest{}
	done := make(chan struct{})
	go func() {
		defer close(done)
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				var hello map[string]any
				if err := proto.ReadFrame(c, &hello); err != nil {
					return
				}
				var ext map[string]any
				if e, ok := hello["extensions"].(map[string]any); ok {
					ext = e
				}
				if err := proto.WriteFrame(c, map[string]any{
					"ok": true, "proto": proto.Version, "server": "fake/0.1",
					"min_proto": 1, "max_proto": 1,
					"domain_id": "fake-domain", "challenge": "fake-challenge"}); err != nil {
					return
				}
				var req map[string]any
				if err := proto.ReadFrame(c, &req); err != nil {
					return
				}
				cap.set(ext, req)
				_ = proto.WriteFrame(c, map[string]any{
					"ok": true, "data": map[string]any{"echo": true}})
			}(conn)
		}
	}()
	return sockPath, cap, func() {
		ln.Close()
		<-done
		os.Remove(sockPath)
	}
}

// seatKey points this test's client at a key file in fleet's shape: fleet/keysig.py's
// vector for seed bytes 0..63 (client/internal/seatkey's test pins it).
func seatKey(t *testing.T, root string) string {
	t.Helper()
	path := filepath.Join(root, "seat.json")
	doc := `{"seed_hex":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f` +
		`202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f",` +
		`"public_key_hex":"335840a9ca2a7a62bcfb83e3df15933c7e091c2dfd9083c26d93a8c468058b9a"}`
	if err := os.WriteFile(path, []byte(doc), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FLEETD_KEY_FILE", path)
	return path
}

// The settings.* forwarders: each verb sends exactly the op and the
// fields its flags named, and the request must carry the caller's proof,
// never a credential in hello — the same authenticated path settings-get uses.
func TestSettingsForwardersSendDeclaredFields(t *testing.T) {
	state := t.TempDir()
	seatKey(t, state)
	sockPath, cap, stop := fakeFleetdAuth(t, state)
	defer stop()

	out, errOut, rc := runCLI(t, "",
		"settings-set", "--sock", sockPath, "--key", "alpha.count",
		"--value", "5", "--expected-version", "3")
	if rc != 0 || errOut != "" || out != "{\"echo\":true}\n" {
		t.Fatalf("settings-set: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	helloExt, req := cap.snapshot()
	if helloExt != nil {
		t.Fatalf("hello extensions: %v", helloExt)
	}
	auth, _ := req["auth"].(map[string]any)
	if auth["key"] != "335840a9ca2a7a62bcfb83e3df15933c7e091c2dfd9083c26d93a8c468058b9a" || len(auth["sig"].(string)) != 128 {
		t.Fatalf("request auth: %v", auth)
	}
	if req["op"] != "settings.set" || req["key"] != "alpha.count" ||
		req["value"] != float64(5) || req["expected_version"] != float64(3) {
		t.Fatalf("settings.set request: %v", req)
	}

	if _, exists := req["empty"]; exists {
		t.Fatalf("unspecified empty acknowledgement reached wire: %v", req)
	}
	if _, exists := req["until"]; exists {
		t.Fatalf("unspecified deadline reached wire: %v", req)
	}
	_, errOut, rc = runCLI(t, "", "settings-set", "--sock", sockPath, "--key", "compaction.fold_auto",
		"--value", "false", "--until", "30m", "--because", "fixture", "--held-by", "seatconfig.auto_compact_enabled")
	_, req = cap.snapshot()
	if rc != 0 || errOut != "" || req["value"] != false || req["until"] != "30m" || req["held_by"] != "seatconfig.auto_compact_enabled" {
		t.Fatalf("autofold pause: rc=%d stderr=%q request=%v", rc, errOut, req)
	}
	for _, empty := range []string{"--empty", "--empty=false"} {
		_, errOut, rc := runCLI(t, "", "settings-set", "--sock", sockPath,
			"--key", "alpha.words", "--value", "[]", "--because", "fixture", empty)
		if rc != 0 || errOut != "" {
			t.Fatalf("%s: rc=%d stderr=%q", empty, rc, errOut)
		}
		_, req = cap.snapshot()
		if req["empty"] != (empty == "--empty") {
			t.Fatalf("explicit empty intent not forwarded: %v", req)
		}
	}

	// --value is a JSON literal: a string needs its quotes, an object
	// parses to a map, and a non-JSON literal is a usage error that
	// never reaches the wire.
	runCLI(t, "",
		"settings-set", "--sock", sockPath, "--key", "alpha.name",
		"--value", "\"staging\"")
	_, req = cap.snapshot()
	if req["value"] != "staging" {
		t.Fatalf("string value: %v", req)
	}
	out2, err2, rc2 := runCLI(t, "",
		"settings-set", "--sock", sockPath, "--key", "alpha.name",
		"--value", "not-json")
	if rc2 != 2 || out2 != "" || !strings.Contains(err2, "JSON literal") {
		t.Fatalf("bad --value: rc=%d stdout=%q stderr=%q", rc2, out2, err2)
	}

	// settings-revert forwards verbatim: --keys splits on commas, and
	// fleetd owns the key-XOR-keys rule — both flags forward both fields.
	runCLI(t, "",
		"settings-revert", "--sock", sockPath, "--keys", "a,b",
		"--expected-version", "2")
	_, req = cap.snapshot()
	keys, _ := req["keys"].([]any)
	if req["op"] != "settings.revert" || len(keys) != 2 ||
		keys[0] != "a" || keys[1] != "b" ||
		req["expected_version"] != float64(2) {
		t.Fatalf("settings.revert --keys request: %v", req)
	}
	runCLI(t, "",
		"settings-revert", "--sock", sockPath, "--key", "a", "--key", "b")
	// (the second --key wins flag parsing; the point is `key` forwards)
	_, req = cap.snapshot()
	if req["key"] != "b" {
		t.Fatalf("settings.revert --key request: %v", req)
	}

	// The field-less ops send op and the proof and NOTHING else — no empty
	// fields map leaks a stray member onto the wire.
	for _, tc := range []struct{ verb, op string }{
		{"settings-snapshot", "settings.snapshot"},
		{"settings-effective", "settings.effective"},
		{"settings-stamped", "settings.stamped"},
	} {
		runCLI(t, "", tc.verb, "--sock", sockPath)
		_, req = cap.snapshot()
		if len(req) != 2 || req["op"] != tc.op || req["auth"] == nil {
			t.Fatalf("%s request: %v", tc.verb, req)
		}
	}

	// settings-explain takes its key positionally.
	runCLI(t, "", "settings-explain", "alpha.count", "--sock", sockPath)
	_, req = cap.snapshot()
	if req["op"] != "settings.explain" ||
		req["key"] != "alpha.count" || len(req) != 3 {
		t.Fatalf("settings.explain request: %v", req)
	}
}

func TestHookAnsweredWritesNoCounterRow(t *testing.T) {
	// The answered path is the hot one: action verbatim on stdout, rc 0,
	// and NO counter file — Append is wired to the three NO ANSWER exits
	// only.
	state := t.TempDir()
	sockPath, stop := fakeFleetd(t, state, "answer")
	out, errOut, rc := runCLI(t, hookStdin,
		"hook", "--sock", sockPath, "--timeout", "2000")
	stop()
	want := "{\"hookSpecificOutput\":{\"additionalContext\":\"x\"}}"
	if rc != 0 || out != want || errOut != "" {
		t.Fatalf("answered hook: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	if _, err := os.Stat(filepath.Join(state, "hooks-unanswered.jsonl")); !os.IsNotExist(err) {
		t.Fatalf("answered call wrote a counter row (stat err %v)", err)
	}
}

// The hook.policy wire contract (ACT 040d19ce00fb): ok:true may carry the
// body child's exit and stderr — a gate denial is exit:2 plus stderr on
// an ANSWER, never a miss — and ok:false may carry detail for the
// counter row. A client that ignored exit would turn the denial into an
// allow, so these bytes are pinned exactly.
func TestHookPolicyExitStderrAreTheAnswer(t *testing.T) {
	// Deny: action verbatim on stdout, the body's stderr verbatim on
	// stderr, exit 2 — and NO counter row: ok:true+exit:2 is an ANSWER.
	state := t.TempDir()
	sockPath, stop := fakeFleetd(t, state, "deny")
	out, errOut, rc := runCLI(t, hookStdin,
		"hook", "--sock", sockPath, "--timeout", "2000")
	stop()
	wantAction := "{\"decision\":\"block\",\"reason\":\"policy\"}"
	if rc != 2 || out != wantAction || errOut != "denied by gate policy\n" {
		t.Fatalf("deny answer: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	if _, err := os.Stat(filepath.Join(state, "hooks-unanswered.jsonl")); !os.IsNotExist(err) {
		t.Fatalf("denial wrote a counter row (stat err %v)", err)
	}

	// Stderr without exit: printed verbatim, rc stays 0.
	state2 := t.TempDir()
	sockPath2, stop2 := fakeFleetd(t, state2, "stderronly")
	out2, err2, rc2 := runCLI(t, hookStdin,
		"hook", "--sock", sockPath2, "--timeout", "2000")
	stop2()
	if rc2 != 0 || out2 != "answer-body" || err2 != "body note\n" {
		t.Fatalf("stderr answer: rc=%d stdout=%q stderr=%q", rc2, out2, err2)
	}
}

// ok:false's detail member lands on the counter row verbatim while why
// stays the error string; the hook_failed response's informational rc
// member needs no client logic and is ignored.
func TestHookOkFalseDetailCounted(t *testing.T) {
	state := t.TempDir()
	sockPath, stop := fakeFleetd(t, state, "detail")
	out, errOut, rc := runCLI(t, hookStdin,
		"hook", "--sock", sockPath, "--timeout", "2000")
	stop()
	if !isUnread("UserPromptSubmit", out, errOut, rc) {
		t.Fatalf("detail miss: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	rows := counterRows(t, state)
	if len(rows) != 1 || rows[0]["why"] != "hook_deadline" ||
		rows[0]["detail"] != "Stop past 20s" {
		t.Fatalf("counter after ok:false detail: %v", rows)
	}

	state2 := t.TempDir()
	sockPath2, stop2 := fakeFleetd(t, state2, "failed")
	out2, err2, rc2 := runCLI(t, hookStdin,
		"hook", "--sock", sockPath2, "--timeout", "2000")
	stop2()
	if rc2 != 1 || out2 != "" || err2 != "fleetc: hook_failed\n" {
		t.Fatalf("hook_failed miss: rc=%d stdout=%q stderr=%q", rc2, out2, err2)
	}
	rows2 := counterRows(t, state2)
	if len(rows2) != 1 || rows2[0]["why"] != "hook_failed" ||
		rows2[0]["detail"] != "body traceback tail" {
		t.Fatalf("counter after hook_failed: %v", rows2)
	}
}

// --timeout is a literal 2000 ms for every verb including hook — the
// client carries no per-event table and no settings reader; the hook
// adapter renders the flag from fleetd.hook_client_seconds. An explicit
// --timeout always wins, in both directions.
func TestHookTimeoutIsLiteralAndExplicitWins(t *testing.T) {
	stopStdin := `{"hook_event_name":"Stop","session_id":"t-1"}`

	// No --timeout: the literal 2 s binds even for Stop — a 2.1 s answer
	// is a call_failed miss, answered unread: the unchecked-call shape the
	// adapter's rendered flag exists to prevent.
	state := t.TempDir()
	sockPath, stop := fakeFleetd(t, state, "slowlate")
	out, errOut, rc := runCLI(t, stopStdin,
		"hook", "--sock", sockPath)
	stop()
	if !isUnread("Stop", out, errOut, rc) {
		t.Fatalf("literal timeout: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	rows := counterRows(t, state)
	if len(rows) != 1 || rows[0]["why"] != "call_failed" {
		t.Fatalf("counter after literal timeout: %v", rows)
	}

	// Explicit --timeout wins upward: 3 s against the same 2.1 s answer
	// gets the ANSWER through.
	state2 := t.TempDir()
	sockPath2, stop2 := fakeFleetd(t, state2, "slowlate")
	out2, err2, rc2 := runCLI(t, stopStdin,
		"hook", "--sock", sockPath2, "--timeout", "3000")
	stop2()
	if rc2 != 0 || out2 != "late-answer" || err2 != "" {
		t.Fatalf("explicit timeout up: rc=%d stdout=%q stderr=%q", rc2, out2, err2)
	}
	if _, err := os.Stat(filepath.Join(state2, "hooks-unanswered.jsonl")); !os.IsNotExist(err) {
		t.Fatalf("answered call wrote a counter row (stat err %v)", err)
	}

	// And downward: 50 ms against a 300 ms answer is a miss.
	state3 := t.TempDir()
	sockPath3, stop3 := fakeFleetd(t, state3, "slow")
	out3, errOut3, rc3 := runCLI(t, hookStdin,
		"hook", "--sock", sockPath3, "--timeout", "50")
	stop3()
	if !isUnread("UserPromptSubmit", out3, errOut3, rc3) {
		t.Fatalf("explicit timeout down: rc=%d stdout=%q stderr=%q", rc3, out3, errOut3)
	}
	rows3 := counterRows(t, state3)
	if len(rows3) != 1 || rows3[0]["why"] != "call_failed" {
		t.Fatalf("counter after explicit timeout down: %v", rows3)
	}
}

func TestKeyFileFlagWins(t *testing.T) {
	state := t.TempDir()
	seatKey(t, state)
	fromEnv := os.Getenv("FLEETD_KEY_FILE")
	raw, err := os.ReadFile(fromEnv)
	if err != nil {
		t.Fatal(err)
	}
	flagged := filepath.Join(t.TempDir(), "other.json")
	if err := os.WriteFile(flagged, raw, 0o600); err != nil {
		t.Fatal(err)
	}
	sockPath, cap, stop := fakeFleetdAuth(t, state)
	defer stop()
	t.Setenv("FLEETD_KEY_FILE", filepath.Join(state, "not-there.json"))
	if _, errOut, rc := runCLI(t, "", "session-whoami", "--sock", sockPath, "--key-file", flagged); rc != 0 {
		t.Fatalf("--key-file: rc=%d stderr=%q", rc, errOut)
	}
	if _, req := cap.snapshot(); req["auth"] == nil {
		t.Fatalf("no proof sent: %v", req)
	}
	if _, _, rc := runCLI(t, "", "session-whoami", "--sock", sockPath); rc != 2 {
		t.Fatalf("a missing env key file: rc=%d", rc)
	}
}

// The binding check on the SHIPPED artifact (ACT 61ca043030c1): a real
// `go build` of the client, observed end-to-end. A front that gives no
// answer inside the deadline reads to the harness as the unread answer
// (exit 0, one line saying so, one counter row); a root no fleetd served is
// exit 1 + empty stdout + one stderr line + one counter row — the
// non-blocking error — and exit 2 remains ONLY on an ok:true gate denial.
func TestBuiltBinaryHookNoAnswerContract(t *testing.T) {
	bin := filepath.Join(t.TempDir(), "fleetc")
	build := exec.Command("go", "build", "-o", bin, ".")
	build.Env = append(os.Environ(), "GOWORK=off")
	if out, err := build.CombinedOutput(); err != nil {
		t.Fatalf("go build: %v\n%s", err, out)
	}
	run := func(sockPath string) (string, string, int) {
		cmd := exec.Command(bin, "hook", "--sock", sockPath, "--timeout", "1000")
		cmd.Stdin = strings.NewReader(hookStdin)
		var out, errb bytes.Buffer
		cmd.Stdout, cmd.Stderr = &out, &errb
		err := cmd.Run()
		rc := 0
		if ee, ok := err.(*exec.ExitError); ok {
			rc = ee.ExitCode()
		} else if err != nil {
			t.Fatalf("run %v: %v", sockPath, err)
		}
		return out.String(), errb.String(), rc
	}

	// Dial failure: the state root exists but nothing listens, and it holds no
	// store, so no fleetd ever served here. The miss is the non-blocking exit 1
	// with one stderr line, never the restart's quiet exit 0 (task/11908).
	state := t.TempDir()
	sockPath := filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o700); err != nil {
		t.Fatal(err)
	}
	out, errOut, rc := run(sockPath)
	if rc != 1 || out != "" || !strings.HasPrefix(errOut, "fleetc: dial ") {
		t.Fatalf("built dial miss: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	rows := counterRows(t, state)
	if len(rows) != 1 || rows[0]["why"] != "dial_failed" {
		t.Fatalf("built counter after dial miss: %v", rows)
	}

	// ok:false in-band: the server answered NO ANSWER.
	state2 := t.TempDir()
	sock2, stop2 := fakeFleetd(t, state2, "okfalse")
	out2, err2, rc2 := run(sock2)
	stop2()
	if !isUnread("UserPromptSubmit", out2, err2, rc2) {
		t.Fatalf("built ok:false miss: rc=%d stdout=%q stderr=%q", rc2, out2, err2)
	}
	rows2 := counterRows(t, state2)
	if len(rows2) != 1 || rows2[0]["why"] != "hook_unavailable" {
		t.Fatalf("built counter after ok:false: %v", rows2)
	}

	// ok:true + exit:2 is a gate's ANSWER, not a miss — the only hook
	// path that still exits 2, with no counter row.
	state3 := t.TempDir()
	sock3, stop3 := fakeFleetd(t, state3, "deny")
	out3, err3, rc3 := run(sock3)
	stop3()
	if rc3 != 2 || out3 != `{"decision":"block","reason":"policy"}` ||
		err3 != "denied by gate policy\n" {
		t.Fatalf("built deny answer: rc=%d stdout=%q stderr=%q", rc3, out3, err3)
	}
	if _, err := os.Stat(filepath.Join(state3, "hooks-unanswered.jsonl")); !os.IsNotExist(err) {
		t.Fatalf("built denial wrote a counter row (stat err %v)", err)
	}
}

// A rendered hook names the wrapper behind `--`. A NO ANSWER then runs it with
// the payload intact and --resume cold in front, in place of the exit-1 miss,
// and the miss still counts; an answered call never reaches it.
func TestHookNoAnswerResumesRenderedWrapper(t *testing.T) {
	dir := t.TempDir()
	wrapper := filepath.Join(dir, "fleet-hook")
	saw := filepath.Join(dir, "saw")
	script := "#!/bin/sh\n{ printf '%s\\n' \"$*\" \"T0=$FLEET_HOOK_T0\"; cat; } >" + saw + "\nprintf cold-out\nexit 2\n"
	if err := os.WriteFile(wrapper, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	state := t.TempDir()
	missing := filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(missing), 0o700); err != nil {
		t.Fatal(err)
	}
	// A served estate: the store file a restart leaves. The socket gone inside
	// one is a restart, so the wrapper is not run and the call fails open.
	if err := os.WriteFile(filepath.Join(state, "state.sqlite3"), []byte("store"), 0o600); err != nil {
		t.Fatal(err)
	}
	out, errOut, rc := runCLI(t, hookStdin, "hook", "--sock", missing, "--timeout", "500", "--hello", "100",
		"--", wrapper, "gate", "stop-guard", "Stop", "20", "stop", "/x/fleet", "chat", "stop-guard")
	if !isUnread("UserPromptSubmit", out, errOut, rc) {
		t.Fatalf("restart: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	if _, err := os.Stat(saw); !os.IsNotExist(err) {
		t.Fatal("a missing socket ran the cold wrapper")
	}
	if rows := counterRows(t, state); len(rows) != 1 || rows[0]["why"] != "dial_failed" {
		t.Fatalf("counter: %v", rows)
	}

	// A live fleetd that answers no still hands the call to the wrapper.
	if runtime.GOOS != "linux" {
		t.Skip("cold wrapper hand-off uses Linux /proc/self/fd")
	}
	live := t.TempDir()
	okSock, stopOK := fakeFleetd(t, live, "okfalse")
	defer stopOK()
	out, errOut, rc = runCLI(t, hookStdin, "hook", "--sock", okSock, "--timeout", "500", "--hello", "100",
		"--", wrapper, "gate", "stop-guard", "Stop", "20", "stop", "/x/fleet", "chat", "stop-guard")
	if rc != 2 || out != "cold-out" || errOut != "" {
		t.Fatalf("resumed: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	raw, err := os.ReadFile(saw)
	if err != nil {
		t.Fatal(err)
	}
	lines := strings.SplitN(string(raw), "\n", 3)
	if lines[0] != "--resume cold gate stop-guard Stop 20 stop /x/fleet chat stop-guard" {
		t.Fatalf("wrapper argv: %q", lines[0])
	}
	if !strings.HasPrefix(lines[1], "T0=") || len(lines[1]) < 6 {
		t.Fatalf("wrapper clock: %q", lines[1])
	}
	if lines[2] != hookStdin {
		t.Fatalf("wrapper stdin: %q", lines[2])
	}
	if rows := counterRows(t, live); len(rows) != 1 || rows[0]["why"] != "hook_unavailable" {
		t.Fatalf("counter: %v", rows)
	}

	// A wrapper that cannot start is the plain miss, and says the guard did not run.
	out, errOut, rc = runCLI(t, hookStdin, "hook", "--sock", okSock, "--timeout", "500",
		"--", filepath.Join(dir, "gone"), "gate")
	if rc != 1 || out != "" || !strings.Contains(errOut, "guard NOT run") {
		t.Fatalf("gone wrapper: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}

	// An answer never touches it.
	os.Remove(saw)
	sockPath, stop := fakeFleetd(t, t.TempDir(), "answer")
	defer stop()
	out, _, rc = runCLI(t, hookStdin, "hook", "--sock", sockPath, "--timeout", "500", "--", wrapper, "gate")
	if rc != 0 || out == "cold-out" {
		t.Fatalf("answered: rc=%d stdout=%q", rc, out)
	}
	if _, err := os.Stat(saw); err == nil {
		t.Fatal("an answered call ran the wrapper")
	}
}

// A hung fleetd spends --hello, never the call's --timeout: bodies run in
// children, so only a hung loop misses a hello.
func TestHookHelloBoundsAHungFleetd(t *testing.T) {
	dir := t.TempDir()
	sockPath := filepath.Join(dir, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o700); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("unix", sockPath) // accepts in the backlog, never says hello
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	began := time.Now()
	out, errOut, rc := runCLI(t, hookStdin, "hook", "--sock", sockPath, "--timeout", "30000", "--hello", "200")
	if took := time.Since(began); !isUnread("UserPromptSubmit", out, errOut, rc) || took > 5*time.Second {
		t.Fatalf("rc=%d stdout=%q stderr=%q took=%v; want the unread answer inside the hello", rc, out, errOut, took)
	}
}

// A settings write waits for its answer past the read deadline: the write is not cancelled when the client stops
// waiting, so a client that gives up at 2 s reports a write that lands as a failure (11-30: the front took 5.4-7.4 s
// per settings write in its first minutes after a restart, and `fab settings set` read `i/o timeout` over a write its
// ledger shows landed). A read keeps the read deadline, and a --timeout the caller names still bounds a write.
func TestSettingsWriteOutwaitsTheReadDeadline(t *testing.T) {
	state := t.TempDir()
	seatKey(t, state)
	sockPath := filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o700); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	defer ln.Close()
	const slow = 2500 * time.Millisecond
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				var hello map[string]any
				if proto.ReadFrame(c, &hello) != nil || proto.WriteFrame(c, map[string]any{
					"ok": true, "proto": proto.Version, "server": "fake/0.1", "min_proto": 1, "max_proto": 1,
					"domain_id": "fake-domain", "challenge": "fake-challenge"}) != nil {
					return
				}
				var req map[string]any
				if proto.ReadFrame(c, &req) != nil {
					return
				}
				time.Sleep(slow)
				_ = proto.WriteFrame(c, map[string]any{"ok": true, "data": map[string]any{
					"rc": 0, "out": []string{"answered " + fmt.Sprint(req["op"])}, "err": []string{}}})
			}(conn)
		}
	}()
	out, errOut, rc := runCLI(t, "", "settings", "set", "k", "v", "--because", "b", "--sock", sockPath)
	if rc != 0 || out != "answered settings.cli_write\n" {
		t.Fatalf("a write slower than the read deadline: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	out, errOut, rc = runCLI(t, "", "settings", "set", "k", "v", "--because", "b", "--sock", sockPath, "--timeout", "500")
	if rc != 2 || !strings.Contains(errOut, "timeout") {
		t.Fatalf("a named --timeout no longer bounds a write: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	out, errOut, rc = runCLI(t, "", "settings", "get", "k", "--sock", sockPath)
	if rc != 2 || !strings.Contains(errOut, "timeout") {
		t.Fatalf("a read lost its read deadline: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
}
