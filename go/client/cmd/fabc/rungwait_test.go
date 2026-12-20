package main

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/fabdtest"
	"github.com/akapug/fleet/client/internal/proto"
)

const (
	rungJobA = "job_aaaaaaaaaaaaaaaaaaaaaaaa"
	rungJobB = "job_bbbbbbbbbbbbbbbbbbbbbbbb"
)

func rungTestPair(t *testing.T, kind int) (*os.File, *os.File) {
	t.Helper()
	fds, err := syscall.Socketpair(syscall.AF_UNIX, kind|syscall.SOCK_CLOEXEC, 0)
	if err != nil {
		t.Fatal(err)
	}
	a, b := os.NewFile(uintptr(fds[0]), "rung-test-a"), os.NewFile(uintptr(fds[1]), "rung-test-b")
	t.Cleanup(func() { a.Close(); b.Close() })
	return a, b
}

func rungTestConn(t *testing.T, f *os.File, kind int) (*net.UnixConn, *rungWaitPeer) {
	t.Helper()
	conn, peer, err := rungWaitSocket(f, kind, nil)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { conn.Close() })
	return conn, peer
}

func startRungTestBroker(t *testing.T, b *fabd.Binding, wait rungWaitCall) (*net.UnixConn, <-chan error) {
	t.Helper()
	a, other := rungTestPair(t, syscall.SOCK_SEQPACKET)
	parent, _ := rungTestConn(t, a, syscall.SOCK_SEQPACKET)
	ctl, peer := rungTestConn(t, other, syscall.SOCK_SEQPACKET)
	scope, err := rungWaitScope(b, b.Project)
	if err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() { done <- serveRungWaitBroker(ctl, peer, b, scope, wait); close(done) }()
	t.Cleanup(func() {
		parent.Close()
		if err := rungReceive(t, done); err != nil {
			t.Error(err)
		}
	})
	return parent, done
}

func rungReceive[T any](t *testing.T, ch <-chan T) T {
	t.Helper()
	select {
	case item := <-ch:
		return item
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for local IPC event")
		var zero T
		return zero
	}
}

func sendRungTestFD(t *testing.T, parent *net.UnixConn, files ...*os.File) {
	t.Helper()
	var rights []int
	for _, f := range files {
		rights = append(rights, int(f.Fd()))
	}
	if n, _, err := parent.WriteMsgUnix([]byte{'w'}, syscall.UnixRights(rights...), nil); n != 1 || err != nil {
		t.Fatalf("send w and SCM_RIGHTS: %d, %v", n, err)
	}
	for _, f := range files {
		f.Close()
	}
}

func rungTestChild(t *testing.T, parent *net.UnixConn) *net.UnixConn {
	t.Helper()
	a, b := rungTestPair(t, syscall.SOCK_STREAM)
	sendRungTestFD(t, parent, b)
	conn, _ := rungTestConn(t, a, syscall.SOCK_STREAM)
	return conn
}

func rungRequest(job string, rev any) proto.Request {
	return proto.Request{Op: "job.wait", Fields: map[string]any{
		"project": "prj_returned_by_submit", "job": job, "seen_revision": rev, "timeout_ms": 30_000,
	}}
}

func TestRungWaitPinsBindingAndPreservesAnswers(t *testing.T) {
	b := &fabd.Binding{Project: "proj", Gateway: &fabd.Door{Host: "door.invalid", IPQoS: "none"}}
	calls := make(chan proto.Request, 3)
	parent, _ := startRungTestBroker(t, b, func(_ context.Context, got *fabd.Binding, req proto.Request) (map[string]any, error) {
		if got != b {
			return nil, errors.New("wait did not reuse the broker's binding")
		}
		calls <- req
		switch req.Fields["seen_revision"] {
		case nil:
			return map[string]any{"job": fabdtest.Job("RUNNING", map[string]any{"job_id": rungJobA, "revision": int64(9007199254740993), "terminal": false})}, nil
		case int64(9007199254740993):
			return nil, &fabd.Refused{Code: "DENIED", Detail: "fixture grant revoked"}
		default:
			return nil, &fabd.Unreachable{Msg: "fixture lost the door", Unsent: true}
		}
	})
	if err := matchRungWait(rungTestChild(t, parent), b, "different-project"); err == nil {
		t.Fatal("broker accepted a different project")
	}
	other := *b.Gateway
	other.Tuned = map[string]int64{"mux_answer_s": 1}
	if err := matchRungWait(rungTestChild(t, parent), &fabd.Binding{Gateway: &other}, b.Project); err == nil {
		t.Fatal("broker accepted a different door configuration with the same host")
	}
	conn := rungTestChild(t, parent)
	if err := matchRungWait(conn, b, b.Project); err != nil {
		t.Fatal(err)
	}
	reply, err := callRungWait(conn, rungRequest(rungJobA, nil))
	if err != nil {
		t.Fatal(err)
	}
	doc, _ := reply["job"].(map[string]any)
	if doc["job_id"] != rungJobA || doc["revision"] != json.Number("9007199254740993") {
		t.Fatalf("wrong wait document: %v", doc)
	}
	_, err = callRungWait(conn, rungRequest(rungJobA, doc["revision"]))
	var refused *fabd.Refused
	if !errors.As(err, &refused) || refused.Code != "DENIED" || refused.Detail != "fixture grant revoked" {
		t.Fatalf("lost typed refusal: %v", err)
	}
	_, err = callRungWait(conn, rungRequest(rungJobA, int64(10)))
	var lost *fabd.Unreachable
	if !errors.As(err, &lost) || !lost.Unsent || lost.Msg != "fixture lost the door" {
		t.Fatalf("lost typed unreachability: %v", err)
	}
	for range 3 {
		got := rungReceive(t, calls)
		if got.Op != "job.wait" || got.Fields["project"] != b.Project || got.Fields["job"] != rungJobA {
			t.Fatalf("unexpected broker operation: %+v", got)
		}
	}
}

func TestRungWaitEOFSeparatesChildren(t *testing.T) {
	b := &fabd.Binding{Project: "proj", Gateway: &fabd.Door{Host: "door.invalid"}}
	started := make(chan string, 2)
	canceled := make(chan string, 2)
	parent, done := startRungTestBroker(t, b, func(ctx context.Context, _ *fabd.Binding, req proto.Request) (map[string]any, error) {
		job := req.Fields["job"].(string)
		started <- job
		<-ctx.Done()
		canceled <- job
		return nil, ctx.Err()
	})
	conns := map[string]*net.UnixConn{}
	results := make(chan error, 2)
	for _, job := range []string{rungJobA, rungJobB} {
		conn := rungTestChild(t, parent)
		conns[job] = conn
		if err := matchRungWait(conn, b, b.Project); err != nil {
			t.Fatal(err)
		}
		go func() { _, err := callRungWait(conn, rungRequest(job, nil)); results <- err }()
		if got := rungReceive(t, started); got != job {
			t.Fatalf("wait entered for %q, want %q", got, job)
		}
	}
	conns[rungJobA].Close()
	if got := rungReceive(t, canceled); got != rungJobA {
		t.Fatalf("child EOF canceled %q instead of %q", got, rungJobA)
	}
	select {
	case got := <-canceled:
		t.Fatalf("child EOF also canceled %q", got)
	default:
	}
	parent.Close()
	if got := rungReceive(t, canceled); got != rungJobB {
		t.Fatalf("control EOF did not cancel %q: %q", rungJobB, got)
	}
	for range 2 {
		var un *fabd.Unreachable
		if err := rungReceive(t, results); !errors.As(err, &un) {
			t.Fatalf("cut IPC lost its unreachable classification: %v", err)
		}
	}
	if err := rungReceive(t, done); err != nil {
		t.Fatal(err)
	}
}

func TestRungWaitMalformedDescriptorsAndNonWaitAreClosed(t *testing.T) {
	b := &fabd.Binding{Project: "proj", Gateway: &fabd.Door{Host: "door.invalid"}}
	called := make(chan struct{}, 1)
	parent, _ := startRungTestBroker(t, b, func(context.Context, *fabd.Binding, proto.Request) (map[string]any, error) {
		called <- struct{}{}
		return nil, errors.New("unexpected wait")
	})
	assertClosed := func(conn *net.UnixConn) {
		t.Helper()
		conn.SetReadDeadline(time.Now().Add(3 * time.Second))
		if _, err := conn.Read(make([]byte, 1)); !errors.Is(err, io.EOF) {
			t.Fatalf("invalid IPC peer was not closed: %v", err)
		}
	}
	a, p := rungTestPair(t, syscall.SOCK_STREAM)
	bFile, q := rungTestPair(t, syscall.SOCK_STREAM)
	sendRungTestFD(t, parent, p, q)
	x, _ := rungTestConn(t, a, syscall.SOCK_STREAM)
	y, _ := rungTestConn(t, bFile, syscall.SOCK_STREAM)
	assertClosed(x)
	assertClosed(y)
	conn := rungTestChild(t, parent)
	if err := matchRungWait(conn, b, b.Project); err != nil {
		t.Fatal(err)
	}
	if err := writeRungWait(conn, map[string]any{"op": "job.cancel", "job": rungJobA, "timeout_ms": 30_000}, rungWaitInput); err != nil {
		t.Fatal(err)
	}
	assertClosed(conn)
	select {
	case <-called:
		t.Fatal("non-wait IPC reached the transport")
	default:
	}
}

func TestRungWaitUnixBindingKeepsItsOriginalCalls(t *testing.T) {
	repo := makeGitRepo(t)
	s := setupEnv(t, (&canned{t: t, jobID: rungJobA, project: "proj_env"}).handle)
	fd, peer := rungTestPair(t, syscall.SOCK_STREAM)
	peer.Close()
	setRungTestClientFD(t, fd)
	rc, _, stderr := captureLogCommand(t, "test", "--repo", repo, "--quiet", rungWaitClientFlag, "--", "true")
	if rc != 0 {
		t.Fatalf("local binding depended on a broker: rc=%d stderr=%q", rc, stderr)
	}
	var ops []string
	for _, call := range s.Seen() {
		ops = append(ops, call.Op)
	}
	if got, want := strings.Join(ops, " "), "source.check job.submit job.wait job.log"; got != want {
		t.Fatalf("local binding made %q, want %q", got, want)
	}
}

func rungTestGateway(t *testing.T) string {
	t.Helper()
	root := t.TempDir()
	config := `{"project":"proj","repo":"repo","gateway":{"host":"door.invalid","port":22,"user":"test","identity":"fixture","known_hosts":"fixture"}}`
	if err := os.WriteFile(filepath.Join(root, "fabd-client.json"), []byte(config), 0o600); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{"FABD_PROJECT", "FABD_REPO", "FABD_SOCKET", "FABD_TOKEN_FILE"} {
		t.Setenv(name, "")
	}
	t.Setenv("FABD_CLIENT_ROOT", root)
	return root
}

func TestRungWaitBrokerEntryPoint(t *testing.T) {
	const helper = "FABC_TEST_RUNG_ENTRYPOINT"
	if root := os.Getenv(helper); root != "" {
		os.Exit(run([]string{"test", "--repo", root, rungWaitBrokerFlag}))
	}
	root := rungTestGateway(t) // deliberately not a checkout: this mode must not enter test parsing/work
	binding, err := fabd.Bind("")
	if err != nil {
		t.Fatal(err)
	}
	a, child := rungTestPair(t, syscall.SOCK_SEQPACKET)
	parent, _ := rungTestConn(t, a, syscall.SOCK_SEQPACKET)
	proc := exec.Command(os.Args[0], "-test.run=^TestRungWaitBrokerEntryPoint$")
	proc.Env = append(os.Environ(), helper+"="+root)
	proc.Stdin = child
	var output bytes.Buffer
	proc.Stdout, proc.Stderr = &output, &output
	if err := proc.Start(); err != nil {
		t.Fatal(err)
	}
	child.Close()
	waited := make(chan error, 1)
	go func() { waited <- proc.Wait() }()
	t.Cleanup(func() {
		parent.Close()
		if err := rungReceive(t, waited); err != nil || output.Len() != 0 {
			t.Errorf("broker exit=%v output=%q", err, output.String())
		}
	})
	conn := rungTestChild(t, parent)
	if err := matchRungWait(conn, binding, binding.Project); err != nil {
		t.Fatal(err)
	}
	if !rungWaitIdle(conn) {
		t.Fatal("an idle matched broker should permit submit")
	}
	parent.Close()
	conn.SetReadDeadline(time.Now().Add(3 * time.Second))
	if _, err := conn.Read(make([]byte, 1)); !errors.Is(err, io.EOF) {
		t.Fatalf("broker subprocess did not close the child socket on control EOF: %v", err)
	}
	if rungWaitIdle(conn) {
		t.Fatal("a broker that died after matching must not permit submit")
	}
}

func TestRungWaitDeadBrokerRefusesBeforeSubmit(t *testing.T) {
	root := rungTestGateway(t)
	fd, peer := rungTestPair(t, syscall.SOCK_STREAM)
	peer.Close()
	setRungTestClientFD(t, fd)
	errText, rc := captureStderr(t, []string{"test", "--repo", root, rungWaitClientFlag, "--", "fixture"})
	if rc != 1 || !strings.Contains(errText, "no matching rung wait broker") || !strings.Contains(errText, "no job submitted") {
		t.Fatalf("dead broker did not fail closed before checkout/submit: rc=%d stderr=%q", rc, errText)
	}
}

func setRungTestClientFD(t *testing.T, file *os.File) {
	t.Helper()
	// cmdTest takes full ownership without leaving an os.File wrapper for the
	// inherited descriptor number that the kernel might subsequently reuse.
	owned, err := syscall.Dup(int(file.Fd()))
	if err != nil {
		t.Fatal(err)
	}
	t.Setenv(rungWaitFDEnv, strconv.Itoa(owned))
}
