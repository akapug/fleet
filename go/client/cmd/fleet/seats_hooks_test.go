package main

import (
	"errors"
	"github.com/akapug/fleet/client/internal/proto"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestCorruptHoldsNeverLoopStopOrMainThread(t *testing.T) {
	for _, event := range []string{"Stop", "UserPromptSubmit", "PreToolUse"} {
		for _, payload := range []string{`{}`, `{"agent_id":" "}`, `{"agent_id":null}`} {
			if corruptHoldBlocks(event, []byte(payload)) {
				t.Fatalf("blocked %s %s", event, payload)
			}
		}
	}
	if corruptHoldBlocks("Stop", []byte(`{"agent_id":"child"}`)) {
		t.Fatal("Stop must never block on corrupt holds")
	}
	if !corruptHoldBlocks("PreToolUse", []byte(`{"agent_id":"child"}`)) {
		t.Fatal("nested PreToolUse must block")
	}
	state, path := deadSocket(t, `{broken`)
	out, stderr, rc := runCLI(t, `{"hook_event_name":"Stop","agent_id":"child"}`, "hook", "--sock", path, "--timeout", "50")
	if !isUnread("Stop", out, stderr, rc) {
		t.Fatalf("Stop rc=%d stdout=%q stderr=%q", rc, out, stderr)
	}
	for _, row := range counterRows(t, state) {
		if row["why"] == "holds_unreadable" {
			return
		}
	}
	t.Fatal("missing holds_unreadable observation")
}

func TestChatWaitRetriesKnownTransientRefusals(t *testing.T) {
	for _, reason := range []string{"authentication_required", "authentication_failed", "session_busy", "session_fenced", "native_binding_unknown", "internal_error"} {
		if !chatWaitTransientRefusal(proto.Response{Error: reason}) {
			t.Fatal(reason)
		}
	}
	if chatWaitTransientRefusal(proto.Response{Error: "no_reader"}) || chatWaitTransientRefusal(proto.Response{Error: "duplicate_beacon"}) {
		t.Fatal("duplicate beacon must stay terminal")
	}
}

func TestHookShortHelloStillRecoversImmediately(t *testing.T) {
	state, path := runDir(t)
	selfPhase(t, state, "ready")
	stop := silentFront(t, path)
	out, stderr, rc := runCLI(t, hookStdin, "hook", "--sock", path, "--timeout", "2000", "--hello", "500")
	if !isUnread("UserPromptSubmit", out, stderr, rc) {
		stop()
		t.Fatalf("first stalled hello rc=%d stdout=%q stderr=%q; want unread", rc, out, stderr)
	}
	if _, err := os.Stat(filepath.Join(state, dialDownFile)); err != nil {
		stop()
		t.Fatal(err)
	}
	began := time.Now()
	out, stderr, rc = runCLI(t, hookStdin, "hook", "--sock", path, "--timeout", "2000", "--hello", "2000")
	took := time.Since(began)
	stop()
	if !isUnread("UserPromptSubmit", out, stderr, rc) || took < 200*time.Millisecond || took > time.Second {
		t.Fatalf("short hello rc=%d stderr=%q took=%v", rc, stderr, took)
	}
	_, recovered := fakeFleetd(t, state, "answer")
	defer recovered()
	out, stderr, rc = runCLI(t, hookStdin, "hook", "--sock", path, "--timeout", "2000")
	if rc != 0 || out != answered {
		t.Fatalf("recovered rc=%d out=%q stderr=%q", rc, out, stderr)
	}
	if _, err := os.Stat(filepath.Join(state, dialDownFile)); !os.IsNotExist(err) {
		t.Fatalf("recovery did not clear marker: %v", err)
	}
}

func TestConsumedStdinDialFailureWasNotSent(t *testing.T) {
	root := t.TempDir()
	socket := filepath.Join(root, "socket")
	if err := os.WriteFile(socket, nil, 0600); err != nil {
		t.Fatal(err)
	}
	input, err := os.CreateTemp(root, "stdin")
	if err != nil {
		t.Fatal(err)
	}
	defer input.Close()
	input.WriteString("fixture body")
	input.Seek(0, 0)
	saved := os.Stdin
	os.Stdin = input
	defer func() { os.Stdin = saved }()
	_, err = cliCallKey(socket, []string{"handoff", "write"}, true, nil, writeSeatKey(t), time.Second)
	if !errors.Is(err, errStdinNotSent) || errors.Is(err, errStdinSpent) || strings.Contains(err.Error(), "whether it landed") {
		t.Fatalf("wrong failure: %v", err)
	}
}

func TestNotifyPushOpenStdinDoesNotHangPastTimeout(t *testing.T) {
	root := t.TempDir()
	socket := filepath.Join(root, "socket")
	if err := os.WriteFile(socket, nil, 0600); err != nil {
		t.Fatal(err)
	}
	readEnd, writeEnd, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer readEnd.Close()
	defer writeEnd.Close()
	saved := os.Stdin
	os.Stdin = readEnd
	defer func() { os.Stdin = saved }()
	words := []string{"notify", "push", "--title", "t"}
	if !readsStdin(words) {
		t.Fatal("control: notify push on a pipe must take stdin")
	}
	done := make(chan error, 1)
	keyPath := writeSeatKey(t)
	started := time.Now()
	go func() {
		_, callErr := cliCallKey(socket, words, true, nil, keyPath, 150*time.Millisecond)
		done <- callErr
	}()
	select {
	case callErr := <-done:
		took := time.Since(started)
		if callErr == nil {
			t.Fatal("open stdin without EOF must fail with timeout, not succeed")
		}
		if !errors.Is(callErr, errStdinTimeout) || !strings.Contains(callErr.Error(), "stdin") ||
			!strings.Contains(callErr.Error(), "timed out") || !strings.Contains(callErr.Error(), "nothing sent") {
			t.Fatalf("wrong timeout failure: %v", callErr)
		}
		if took > time.Second {
			t.Fatalf("timed out too slowly: %v", took)
		}
	case <-time.After(time.Second):
		writeEnd.Close()
		<-done
		t.Fatal("cliCallKey hung on open stdin past 150ms timeout")
	}
	outcome := serveCLI("notify")([]string{"--key-file", keyPath, "--timeout", "100", "push", "--title", "t"}, routeCall{socket: socket})
	if !outcome.served || outcome.exit != 2 || outcome.miss != nil {
		t.Fatalf("serveCLI open stdin outcome=%+v; want served exit 2", outcome)
	}
	goodRead, goodWrite, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer goodRead.Close()
	if _, err := goodWrite.WriteString("disk 91%\n"); err != nil {
		t.Fatal(err)
	}
	goodWrite.Close()
	body, err := readStdinBounded(goodRead, time.Second)
	if err != nil || string(body) != "disk 91%\n" {
		t.Fatalf("readStdinBounded closed pipe: body=%q err=%v", string(body), err)
	}
}

func TestCliRetriesSaturationWithBufferedBody(t *testing.T) {
	socket := filepath.Join(t.TempDir(), "socket")
	listener, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	requests := make(chan map[string]any, 2)
	go func() {
		for i := 0; i < 2; i++ {
			conn, err := listener.Accept()
			if err != nil {
				return
			}
			var hello, request map[string]any
			if proto.ReadFrame(conn, &hello) != nil {
				conn.Close()
				return
			}
			if proto.WriteFrame(conn, map[string]any{"ok": true, "proto": proto.Version, "min_proto": proto.Version, "max_proto": proto.Version, "domain_id": "fixture", "challenge": "fixture"}) != nil {
				conn.Close()
				return
			}
			if proto.ReadFrame(conn, &request) != nil {
				conn.Close()
				return
			}
			requests <- request
			if i == 0 {
				proto.WriteFrame(conn, map[string]any{"ok": false, "error": "work_saturated"})
			} else {
				proto.WriteFrame(conn, map[string]any{"ok": true, "data": map[string]any{"lines": []string{"accepted"}, "rc": 0}})
			}
			conn.Close()
		}
	}()
	body := "fixture input"
	answer, err := cliCallKey(socket, []string{"handoff", "write"}, true, &body, writeSeatKey(t), time.Second)
	if err != nil || len(answer.Lines) != 1 || answer.Lines[0] != "accepted" {
		t.Fatalf("answer=%+v err=%v", answer, err)
	}
	for i := 0; i < 2; i++ {
		select {
		case request := <-requests:
			if request["stdin"] != body {
				t.Fatalf("lost body: %v", request)
			}
		default:
			t.Fatal("missing retry")
		}
	}
}

func TestOwnerDoorEntranceIsDiscoverableWithoutDaemon(t *testing.T) {
	table := &routeTable{Routes: map[string]string{"fleet door": routeNew}}
	if bad := table.unserved(t.TempDir()); len(bad) != 0 {
		t.Fatalf("door refused by mint: %v", bad)
	}
	if got := routeStatus(table, t.TempDir(), "fleet door"); got != "moved" {
		t.Fatalf("door status: %s", got)
	}
	if !strings.Contains(productHelp(table, t.TempDir(), "fleet"), "door") {
		t.Fatal("door absent from product help")
	}
	for _, verb := range compiledHandlers()["front"] {
		if verb == "fleet door" {
			return
		}
	}
	t.Fatal("door absent from compiled front entrances")
}
