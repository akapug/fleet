package fabd

import (
	"encoding/base64"
	"encoding/json"
	"errors"
	"io"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/fabdtest"
	"github.com/akapug/fleet/client/internal/proto"
)

func testBinding(t *testing.T, s *fabdtest.Server) *Binding {
	t.Helper()
	token := "tok_test"
	return &Binding{Socket: s.Socket, Token: &token, Project: "proj", Repo: "repo"}
}

func okReply(fields map[string]any) map[string]any {
	out := map[string]any{"ok": true}
	for k, v := range fields {
		out[k] = v
	}
	return out
}

func TestCallRoundTrip(t *testing.T) {
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		return okReply(map[string]any{"echo_op": op, "echo_project": fields["project"]})
	})
	b := testBinding(t, s)
	reply, err := Call(b, proto.Request{Op: "whoami"}, "", 0)
	if err != nil {
		t.Fatalf("Call: %v", err)
	}
	if reply["echo_op"] != "whoami" {
		t.Fatalf("reply = %v", reply)
	}
	hellos := s.Hellos()
	if len(hellos) != 1 {
		t.Fatalf("hellos = %v", hellos)
	}
	hello := hellos[0]
	if hello["op"] != "hello" || hello["client"] != ClientName || hello["proto"] != float64(1) {
		t.Fatalf("hello = %v", hello)
	}
	if hello["token"] != "tok_test" {
		t.Fatalf("hello token = %v", hello["token"])
	}
	seen := s.Seen()
	if len(seen) != 1 || seen[0].Op != "whoami" {
		t.Fatalf("seen = %+v", seen)
	}
}

func TestCallRefused(t *testing.T) {
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": false, "error": "UNAUTHENTICATED", "detail": "bad token"}
	})
	_, err := Call(testBinding(t, s), proto.Request{Op: "whoami"}, "", 0)
	var ref *Refused
	if !errors.As(err, &ref) {
		t.Fatalf("err = %v, want Refused", err)
	}
	if ref.Code != "UNAUTHENTICATED" || ref.Detail != "bad token" {
		t.Fatalf("refused = %+v", ref)
	}
	if ref.Error() != "UNAUTHENTICATED: bad token" {
		t.Fatalf("Error() = %q", ref.Error())
	}
}

func TestCallUnreachableDeadSocket(t *testing.T) {
	b := &Binding{Socket: filepath.Join(t.TempDir(), "nope.sock"), Token: ptr("x")}
	_, err := Call(b, proto.Request{Op: "whoami"}, "", 0)
	var un *Unreachable
	if !errors.As(err, &un) {
		t.Fatalf("err = %v, want Unreachable", err)
	}
	if !strings.HasPrefix(un.Error(), "connect ") {
		t.Fatalf("unreachable = %q", un.Error())
	}
}

func TestCallWithoutTokenOmitsHelloToken(t *testing.T) {
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		return okReply(nil)
	})
	b := &Binding{Socket: s.Socket} // no token: hello carries none
	if _, err := Call(b, proto.Request{Op: "ping"}, "", 0); err != nil {
		t.Fatalf("Call without token: %v", err)
	}
	hello := s.Hellos()[0]
	if _, present := hello["token"]; present {
		t.Fatalf("hello carried a token with none bound: %v", hello)
	}
}

func TestCallRetryingRetriesUnreachableOnly(t *testing.T) {
	old := retryDelays
	retryDelays = []time.Duration{time.Millisecond, time.Millisecond}
	t.Cleanup(func() { retryDelays = old })

	var calls atomic.Int32
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		n := calls.Add(1)
		if n < 3 {
			return nil // drop the connection: Unreachable
		}
		return okReply(map[string]any{"n": n})
	})
	reply, err := CallRetrying(testBinding(t, s), proto.Request{Op: "whoami"}, "")
	if err != nil {
		t.Fatalf("CallRetrying: %v", err)
	}
	if NumInt(reply["n"]) != 3 || calls.Load() != 3 {
		t.Fatalf("calls=%d reply=%v", calls.Load(), reply)
	}
}

func TestCallRetryingRefusedIsNotRetried(t *testing.T) {
	old := retryDelays
	retryDelays = []time.Duration{time.Millisecond}
	t.Cleanup(func() { retryDelays = old })
	var calls atomic.Int32
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		calls.Add(1)
		return map[string]any{"ok": false, "error": "INVALID", "detail": "no"}
	})
	_, err := CallRetrying(testBinding(t, s), proto.Request{Op: "job.get"}, "k")
	var ref *Refused
	if !errors.As(err, &ref) {
		t.Fatalf("err = %v, want Refused", err)
	}
	if calls.Load() != 1 {
		t.Fatalf("a Refused was retried: calls=%d", calls.Load())
	}
}

func TestCallRetryingExhaustsWithKeyHint(t *testing.T) {
	old := retryDelays
	retryDelays = []time.Duration{time.Millisecond, time.Millisecond}
	t.Cleanup(func() { retryDelays = old })
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		return nil
	})
	_, err := CallRetrying(testBinding(t, s), proto.Request{Op: "job.submit"}, "fabc-abc")
	var un *Unreachable
	if !errors.As(err, &un) {
		t.Fatalf("err = %v, want Unreachable", err)
	}
	if !strings.HasSuffix(un.Error(), "; outcome UNKNOWN, retry with --key fabc-abc") {
		t.Fatalf("unreachable = %q", un.Error())
	}
	// 1 immediate + len(retryDelays) sleeps = 3 attempts, each through
	// hello and the request frame before the drop.
	if len(s.Hellos()) != 3 || len(s.Seen()) != 3 {
		t.Fatalf("hellos=%d seen=%d, want 3 attempts each",
			len(s.Hellos()), len(s.Seen()))
	}
}

func TestDeadlineConnTimesOutPerOperation(t *testing.T) {
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		time.Sleep(300 * time.Millisecond)
		return okReply(nil)
	})
	b := testBinding(t, s)
	start := time.Now()
	_, err := Call(b, proto.Request{Op: "whoami"}, "", 50*time.Millisecond)
	if err == nil {
		t.Fatal("expected a timeout")
	}
	var un *Unreachable
	if !errors.As(err, &un) {
		t.Fatalf("err = %v, want Unreachable", err)
	}
	if elapsed := time.Since(start); elapsed > 5*time.Second {
		t.Fatalf("timeout took %v — an absolute deadline would bill the sleep", elapsed)
	}
}

func TestExitFor(t *testing.T) {
	cases := []struct {
		job  map[string]any
		want int
	}{
		{map[string]any{"state": "SUCCEEDED"}, 0},
		{map[string]any{"state": "FAILED", "exit_code": json.Number("3")}, 3},
		{map[string]any{"state": "FAILED", "exit_code": nil}, 1},
		{map[string]any{"state": "FAILED"}, 1},
		{map[string]any{"state": "FAILED", "exit_code": json.Number("0")}, 1},
		{map[string]any{"state": "CANCELLED"}, 130},
		{map[string]any{"state": "RUNNING"}, ExitUnknown},
		{map[string]any{"state": "UNKNOWN"}, ExitUnknown},
	}
	for _, c := range cases {
		if got := ExitFor(c.job); got != c.want {
			t.Errorf("ExitFor(%v) = %d, want %d", c.job["state"], got, c.want)
		}
	}
}

func TestFollowReturnsTerminalJob(t *testing.T) {
	var waits atomic.Int32
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if op == "job.wait" {
			n := waits.Add(1)
			if n == 1 {
				if fields["seen_revision"] != nil {
					t.Errorf("first wait seen_revision = %v, want nil", fields["seen_revision"])
				}
				return okReply(map[string]any{"job": fabdtest.Job("RUNNING", map[string]any{
					"revision": 4, "terminal": false, "phase": "exec"})})
			}
			return okReply(map[string]any{"job": fabdtest.Job("SUCCEEDED", map[string]any{
				"revision": 5})})
		}
		return okReply(nil)
	})
	job, err := Follow(testBinding(t, s), "proj", "job_1", true)
	if err != nil {
		t.Fatalf("Follow: %v", err)
	}
	if Str(job["state"]) != "SUCCEEDED" {
		t.Fatalf("job = %v", job)
	}
	if waits.Load() != 2 {
		t.Fatalf("waits = %d, want 2 (long-poll loop, not get+sleep)", waits.Load())
	}
	// The second wait carried the first job's revision as seen_revision.
	var waitFields []map[string]any
	for _, r := range s.Seen() {
		if r.Op == "job.wait" {
			waitFields = append(waitFields, r.Fields)
		}
	}
	if len(waitFields) != 2 {
		t.Fatalf("wait requests = %d", len(waitFields))
	}
	if waitFields[0]["seen_revision"] != nil {
		t.Fatalf("first seen_revision = %v", waitFields[0]["seen_revision"])
	}
	if NumInt(waitFields[1]["seen_revision"]) != 4 {
		t.Fatalf("second seen_revision = %v, want 4", waitFields[1]["seen_revision"])
	}
	if NumInt(waitFields[0]["timeout_ms"]) != 30000 {
		t.Fatalf("timeout_ms = %v", waitFields[0]["timeout_ms"])
	}
}

func TestFollowUnknownState(t *testing.T) {
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		return okReply(map[string]any{"job": fabdtest.Job("UNKNOWN", map[string]any{
			"terminal": false, "reason": "node lost"})})
	})
	job, err := Follow(testBinding(t, s), "proj", "job_1", true)
	if err != nil {
		t.Fatalf("Follow: %v", err)
	}
	if Str(job["state"]) != "UNKNOWN" {
		t.Fatalf("job = %v", job)
	}
}

func TestPrintLogPages(t *testing.T) {
	pages := []map[string]any{
		{"text": "aGVsbG8=", "next": 5, "eof": false}, // "hello"
		{"text": "IHdvcmxk", "next": 11, "eof": true}, // " world"
	}
	var mu sync.Mutex
	var offsets []any
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if op != "job.log" {
			return okReply(nil)
		}
		mu.Lock()
		offsets = append(offsets, fields["offset"])
		page := pages[len(offsets)-1]
		mu.Unlock()
		return okReply(page)
	})
	var out strings.Builder
	if err := PrintLog(testBinding(t, s), "proj", "job_1", &out); err != nil {
		t.Fatalf("PrintLog: %v", err)
	}
	if out.String() != "hello world" {
		t.Fatalf("log = %q", out.String())
	}
	mu.Lock()
	defer mu.Unlock()
	if len(offsets) != 2 || NumInt(offsets[0]) != 0 || NumInt(offsets[1]) != 5 {
		t.Fatalf("offsets = %v", offsets)
	}
}

// 11-15 job_73b661fdaf9733cae74bcd86: a 1,378,361-byte log whose stored copy held its last 1 MiB; `fab test` printed that
// copy as the job's output and the push rung refused modules that had run as "never started". A finished job whose stored
// copy is short of its total prints the node's whole file.
func TestPrintWholeLogReadsTheNodeFileWhenTheStoredCopyIsCut(t *testing.T) {
	b64 := func(s string) string { return base64.StdEncoding.EncodeToString([]byte(s)) }
	whole := "PUSH-START tests.early 1\nPUSH-END tests.early\nPUSH-START tests.late 1\n"
	tail := whole[len(whole)-len("PUSH-START tests.late 1\n"):]
	var mu sync.Mutex
	var asks []map[string]any
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		mu.Lock()
		asks = append(asks, fields)
		mu.Unlock()
		if op != "job.log" {
			return okReply(nil)
		}
		if fields["node"] == true {
			off := NumInt(fields["offset"])
			if off == 0 {
				return okReply(map[string]any{"text": b64(whole[:10]), "next": 10, "size": len(whole), "eof": false})
			}
			return okReply(map[string]any{"text": b64(whole[off:]), "next": len(whole), "size": len(whole), "eof": true})
		}
		return okReply(map[string]any{"text": b64(tail), "next": len(tail), "eof": true,
			"total": len(whole), "stored": len(tail)})
	})
	var out, warn strings.Builder
	if err := PrintWholeLog(testBinding(t, s), "proj", "job_1", &out, &warn); err != nil {
		t.Fatalf("PrintWholeLog: %v", err)
	}
	if out.String() != whole {
		t.Fatalf("log = %q, want the node's whole file %q", out.String(), whole)
	}
	if warn.String() != "" {
		t.Fatalf("warn = %q", warn.String())
	}
	// The cut stored copy alone (PrintLog) is the defect this replaces: it loses the head.
	var cut strings.Builder
	if err := PrintLog(testBinding(t, s), "proj", "job_1", &cut); err != nil {
		t.Fatalf("PrintLog: %v", err)
	}
	if strings.Contains(cut.String(), "tests.early") {
		t.Fatalf("the fixture's stored copy must lack the head: %q", cut.String())
	}
}

func TestPrintWholeLogSaysWhatIsMissingWhenTheNodeFileIsGone(t *testing.T) {
	b64 := func(s string) string { return base64.StdEncoding.EncodeToString([]byte(s)) }
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if fields["node"] == true {
			return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "node-a holds no log for job_1 any more"}
		}
		return okReply(map[string]any{"text": b64("tail\n"), "next": 5, "eof": true, "total": 900, "stored": 5})
	})
	var out, warn strings.Builder
	if err := PrintWholeLog(testBinding(t, s), "proj", "job_1", &out, &warn); err != nil {
		t.Fatalf("PrintWholeLog: %v", err)
	}
	if out.String() != "tail\n" {
		t.Fatalf("log = %q", out.String())
	}
	if !strings.Contains(warn.String(), "last 5 of 900 bytes") || !strings.Contains(warn.String(), "first 895 bytes are not printed") {
		t.Fatalf("warn = %q", warn.String())
	}
}

func TestPrintWholeLogOfAWholeStoredCopyNeverAsksTheNode(t *testing.T) {
	b64 := func(s string) string { return base64.StdEncoding.EncodeToString([]byte(s)) }
	var mu sync.Mutex
	nodeAsks := 0
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if fields["node"] == true {
			mu.Lock()
			nodeAsks++
			mu.Unlock()
		}
		if NumInt(fields["offset"]) == 0 {
			return okReply(map[string]any{"text": b64("hello"), "next": 5, "eof": false, "total": 11, "stored": 11})
		}
		return okReply(map[string]any{"text": b64(" world"), "next": 11, "eof": true, "total": 11, "stored": 11})
	})
	var out, warn strings.Builder
	if err := PrintWholeLog(testBinding(t, s), "proj", "job_1", &out, &warn); err != nil {
		t.Fatalf("PrintWholeLog: %v", err)
	}
	if out.String() != "hello world" || warn.String() != "" {
		t.Fatalf("log = %q warn = %q", out.String(), warn.String())
	}
	mu.Lock()
	defer mu.Unlock()
	if nodeAsks != 0 {
		t.Fatalf("asked the node %d times for a whole stored copy", nodeAsks)
	}
}

func TestBindSocketTokenFile(t *testing.T) {
	dir := t.TempDir()
	tokenFile := filepath.Join(dir, "token")
	if err := os.WriteFile(tokenFile, []byte("  tok_abc\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FABD_SOCKET", "/tmp/fabd.sock")
	t.Setenv("FABD_TOKEN_FILE", tokenFile)
	t.Setenv("FABD_PROJECT", "p_env")
	t.Setenv("FABD_REPO", "r_env")
	b, err := Bind("")
	if err != nil {
		t.Fatalf("Bind: %v", err)
	}
	if b.Socket != "/tmp/fabd.sock" || b.Token == nil || *b.Token != "tok_abc" {
		t.Fatalf("binding = %+v", b)
	}
	if b.Project != "p_env" || b.Repo != "r_env" {
		t.Fatalf("binding project/repo = %q/%q", b.Project, b.Repo)
	}
}

func TestBindNoBinding(t *testing.T) {
	for _, k := range []string{"FABD_SOCKET", "FABD_TOKEN_FILE", "FABD_CLIENT_ROOT",
		"FABD_PROJECT", "FABD_REPO"} {
		t.Setenv(k, "")
	}
	_, err := Bind("")
	if err == nil || !strings.Contains(err.Error(), "no fabd bound") {
		t.Fatalf("err = %v", err)
	}
}

func TestBindClientRootConf(t *testing.T) {
	dir := t.TempDir()
	conf := `{"socket": "/tmp/from-conf.sock", "token_file": "tok", "project": "p_conf", "repo": "r_conf"}`
	if err := os.WriteFile(filepath.Join(dir, "fabd-client.json"), []byte(conf), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "tok"), []byte("tok_conf\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	for _, k := range []string{"FABD_SOCKET", "FABD_TOKEN_FILE", "FABD_PROJECT", "FABD_REPO", "FABD_CLIENT_ROOT"} {
		t.Setenv(k, "")
	}
	b, err := Bind(dir)
	if err != nil {
		t.Fatalf("Bind: %v", err)
	}
	// token_file is relative: joined under the client root.
	if b.Socket != "/tmp/from-conf.sock" || *b.Token != "tok_conf" {
		t.Fatalf("binding = %+v", b)
	}
	if b.Project != "p_conf" || b.Repo != "r_conf" {
		t.Fatalf("binding project/repo = %q/%q", b.Project, b.Repo)
	}
}

func ptr(s string) *string { return &s }

// 11-14: each restart of the door's fabd (7 that night) cut every call in flight. A ResendSafe op that got no answer is
// sent again on retryDelays and lands on the next fabd; the bundle goes again whole.
func TestAResendSafeCallCutByARestartIsSentAgain(t *testing.T) {
	t.Cleanup(SetRetryDelays([]time.Duration{time.Millisecond, time.Millisecond}))
	var calls atomic.Int32
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if calls.Add(1) == 1 {
			return nil // the restart: the request arrived, no answer went back
		}
		return okReply(map[string]any{"tree": "t"})
	})
	bundle := filepath.Join(t.TempDir(), "source.bundle")
	if err := os.WriteFile(bundle, []byte("bundle bytes"), 0o600); err != nil {
		t.Fatal(err)
	}
	reply, err := Call(testBinding(t, s), proto.Request{Op: "source.put", Fields: map[string]any{"size": 12}}, bundle, 0)
	if err != nil || Str(reply["tree"]) != "t" {
		t.Fatalf("source.put across a restart = %v, %v", reply, err)
	}
	if got := s.Streamed(); len(got) != 2 || string(got[0]) != "bundle bytes" || string(got[1]) != "bundle bytes" {
		t.Fatalf("streamed = %q, want the whole bundle twice", got)
	}

	calls.Store(0)
	sink := filepath.Join(t.TempDir(), "artifacts.tar")
	if _, err := CallSink(testBinding(t, s), proto.Request{Op: "job.artifacts"}, sink, 0); err != nil {
		t.Fatalf("job.artifacts across a restart: %v", err)
	}
	if n := calls.Load(); n != 2 {
		t.Fatalf("job.artifacts asked %d times, want 2", n)
	}
}

func TestAnOpNotSafeToResendIsNeverSentTwice(t *testing.T) {
	t.Cleanup(SetRetryDelays([]time.Duration{time.Millisecond, time.Millisecond}))
	for _, op := range []string{"job.submit", "node.book", "admin.node.hold", "node.maintenance"} {
		var calls atomic.Int32
		s := fabdtest.New(t, func(string, map[string]any) map[string]any {
			if calls.Add(1) == 1 {
				return nil
			}
			return okReply(nil)
		})
		_, err := Call(testBinding(t, s), proto.Request{Op: op}, "", 0)
		var un *Unreachable
		if !errors.As(err, &un) || calls.Load() != 1 {
			t.Fatalf("%s after a cut: %v, sent %d times; want Unreachable, sent once", op, err, calls.Load())
		}
	}
}

func TestAResendSafeOpStopsAfterItsScheduleAndARefusalIsFinal(t *testing.T) {
	t.Cleanup(SetRetryDelays([]time.Duration{time.Millisecond, time.Millisecond}))
	var calls atomic.Int32
	gone := fabdtest.New(t, func(string, map[string]any) map[string]any { calls.Add(1); return nil })
	_, err := Call(testBinding(t, gone), proto.Request{Op: "node.gc"}, "", 0)
	var un *Unreachable
	if !errors.As(err, &un) || calls.Load() != 3 {
		t.Fatalf("node.gc with no fabd answering: %v, sent %d times; want Unreachable after 3", err, calls.Load())
	}
	calls.Store(0)
	busy := fabdtest.New(t, func(string, map[string]any) map[string]any {
		calls.Add(1)
		return map[string]any{"ok": false, "error": "BUSY", "detail": "a gc pass already runs"}
	})
	_, err = Call(testBinding(t, busy), proto.Request{Op: "node.gc"}, "", 0)
	var refused *Refused
	if !errors.As(err, &refused) || calls.Load() != 1 {
		t.Fatalf("a refused node.gc: %v, sent %d times; want Refused once", err, calls.Load())
	}
}

// shrinkDrain makes a drain's redial quick: drainStart past the refusal's wait_s, drainRedial between dials.
func shrinkDrain(t *testing.T, start time.Duration) {
	oldStart, oldRedial := drainStart, drainRedial
	drainStart, drainRedial = start, time.Millisecond
	t.Cleanup(func() { drainStart, drainRedial = oldStart, oldRedial })
}

// 11-14: each restart of the door's fabd cut every call in flight. A stopping fabd now refuses a connection that has sent
// no request DRAINING; nothing was asked, so the client dials again whatever the op, and the call lands on the next fabd once.
func TestAnyOpRefusedDrainingIsDialedAgainAndSentOnceToTheNextFabd(t *testing.T) {
	shrinkDrain(t, 2*time.Second)
	for _, entry := range []struct {
		name string
		call func(*Binding, proto.Request) (map[string]any, error)
	}{
		{"Call", func(b *Binding, r proto.Request) (map[string]any, error) { return Call(b, r, "", 0) }},
		{"CallRetrying", func(b *Binding, r proto.Request) (map[string]any, error) { return CallRetrying(b, r, "") }},
		{"CallFollowing", CallFollowing},
	} {
		var sent atomic.Int32
		s := fabdtest.New(t, func(op string, _ map[string]any) map[string]any {
			sent.Add(1)
			return okReply(map[string]any{"by": "next"})
		})
		var refusals atomic.Int32
		s.RefuseHello(func() map[string]any {
			if refusals.Add(1) > 2 {
				return nil // the next fabd
			}
			return map[string]any{"ok": false, "error": "DRAINING", "wait_s": 0, "detail": "fabd is stopping"}
		})
		reply, err := entry.call(testBinding(t, s), proto.Request{Op: "node.book"})
		if err != nil || Str(reply["by"]) != "next" {
			t.Fatalf("%s through a drain = %v, %v; want the next fabd's answer", entry.name, reply, err)
		}
		if sent.Load() != 1 || refusals.Load() != 3 {
			t.Fatalf("%s: request sent %d times over %d hellos; want once, after two DRAINING", entry.name, sent.Load(), refusals.Load())
		}
	}
}

// 12-01 (job_358880d1b9fe79f6c4f8682f): a `fab gate --join` log ended on the refusal's line for an hour while the client
// followed its running job; the next fabd had answered within 67 s and nothing said so. The end of the wait is one line.
func TestTheEndOfADrainWaitIsSaidOnce(t *testing.T) {
	shrinkDrain(t, 2*time.Second)
	s := fabdtest.New(t, func(string, map[string]any) map[string]any { return okReply(map[string]any{"by": "next"}) })
	var refusals atomic.Int32
	s.RefuseHello(func() map[string]any {
		if refusals.Add(1) > 2 {
			return nil
		}
		return map[string]any{"ok": false, "error": "DRAINING", "wait_s": 0, "detail": "fabd is stopping"}
	})
	old := os.Stderr
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stderr = w
	done := make(chan []byte)
	go func() { buf, _ := io.ReadAll(r); done <- buf }()
	_, cerr := Call(testBinding(t, s), proto.Request{Op: "job.wait"}, "", 0)
	_, plain := Call(testBinding(t, s), proto.Request{Op: "job.wait"}, "", 0)
	w.Close()
	os.Stderr = old
	said := string(<-done)
	if cerr != nil || plain != nil {
		t.Fatalf("calls through and after a drain: %v, %v", cerr, plain)
	}
	if n := strings.Count(said, "fab: the next fabd answered job.wait "); n != 1 {
		t.Fatalf("stderr = %q; want the drain's end said once, and nothing for a call with no drain", said)
	}
}

func TestADrainNoFabdAnswersAfterEndsUnsentAndNamed(t *testing.T) {
	shrinkDrain(t, 50*time.Millisecond)
	var sent atomic.Int32
	s := fabdtest.New(t, func(string, map[string]any) map[string]any { sent.Add(1); return okReply(nil) })
	s.RefuseHello(func() map[string]any {
		return map[string]any{"ok": false, "error": "DRAINING", "wait_s": 0, "detail": "fabd is stopping"}
	})
	_, err := Call(testBinding(t, s), proto.Request{Op: "job.submit"}, "", 0)
	var un *Unreachable
	if !errors.As(err, &un) || !un.Unsent || !strings.Contains(un.Msg, "fabd was stopping") ||
		!strings.Contains(un.Msg, "job.submit was never sent") {
		t.Fatalf("a drain that never ends = %#v; want an unsent Unreachable naming it", err)
	}
	if sent.Load() != 0 {
		t.Fatalf("job.submit reached an op %d times through DRAINING refusals", sent.Load())
	}
}

func TestAnOtherHelloRefusalIsStillAnAnswer(t *testing.T) {
	shrinkDrain(t, time.Second)
	s := fabdtest.New(t, func(string, map[string]any) map[string]any { return okReply(nil) })
	var hellos atomic.Int32
	s.RefuseHello(func() map[string]any {
		hellos.Add(1)
		return map[string]any{"ok": false, "error": "PROTO_FLOOR", "detail": "old"}
	})
	_, err := Call(testBinding(t, s), proto.Request{Op: "node.book"}, "", 0)
	var refused *Refused
	if !errors.As(err, &refused) || refused.Code != "PROTO_FLOOR" || hellos.Load() != 1 {
		t.Fatalf("PROTO_FLOOR = %v after %d hellos; want the refusal, once", err, hellos.Load())
	}
}
