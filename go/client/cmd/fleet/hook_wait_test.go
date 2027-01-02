package main

import (
	"encoding/json"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestTheHooksWaitWakesWithAMessageAndWithNothingElse(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	t.Setenv("FLEET_NATIVE_SOCK", "")
	t.Setenv("XDG_CACHE_HOME", t.TempDir())
	refused := func(code string) proto.Response { return proto.Response{OK: false, Error: code, Detail: "why"} }
	over := proto.Response{OK: true, Data: json.RawMessage(`{"ring":null,"token":"t","superseded":true}`)}
	row := ringAnswer("ring-1", "[fleet chat dm → seat-a] bob: hello")
	later := strconv.FormatInt(time.Now().Add(time.Hour).Unix(), 10)
	for name, c := range map[string]struct {
		until   string
		answers []proto.Response
		rc      int
		says    string
		rungs   int
	}{
		"a message":                  {later, []proto.Response{row}, 75, "bob: hello", 1},
		"a rest, no roster, and one": {later, []proto.Response{refused("resting"), refused("no_roster"), row}, 75, "bob: hello", 1},
		"a newer wait":               {later, []proto.Response{over}, 0, "", 0},
		"left out":                   {later, []proto.Response{refused("hook_wait_off")}, 0, "", 0},
		"its time is over":           {"1", nil, 75, "starts again", 0},
	} {
		t.Run(name, func(t *testing.T) {
			t.Setenv(hookWaitUntil, c.until)
			var asked atomic.Int32
			keyPath, sock, seen := chatFakeFleetd(t, func(op string, fields map[string]any) proto.Response {
				if op == "chat.wait" {
					return c.answers[min(int(asked.Add(1)), len(c.answers))-1]
				}
				return proto.Response{OK: true, Data: json.RawMessage("{}")}
			})
			out, errOut, rc := runCLI(t, "", "chat", "wait", "--sock", sock, "--key-file", keyPath, "--seat", "seat-a", "--replace", "--bundle", "600", "--hook")
			if rc != c.rc || out != "" || strings.Count(errOut, "\n") != min(len(c.says), 1) || !strings.Contains(errOut, c.says) {
				t.Fatalf("rc=%d stdout=%q stderr=%q", rc, out, errOut)
			}
			if n := len(opsOf(seen(), "chat.rung")); n != c.rungs {
				t.Fatalf("chat.rung asked %d times, want %d", n, c.rungs)
			}
			for _, fields := range opsOf(seen(), "chat.wait") {
				if client := fields["client"].(map[string]any); client["hook"] != true || client["replace"] != true {
					t.Fatalf("the wait does not say whose it is: %v", client)
				}
			}
		})
	}
}

// A write can fail after the reader check. Neither a hook's fallback nor an ordinary wait may consume that row.
func TestWaitLeavesAnUnwrittenRingUnread(t *testing.T) {
	full, err := os.OpenFile("/dev/full", os.O_WRONLY, 0)
	if err != nil {
		t.Skip(err)
	}
	defer full.Close()
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	t.Setenv("FLEET_NATIVE_SOCK", "")
	t.Setenv("CLAUDE_CODE_MESSAGING_SOCKET", "")
	t.Setenv("XDG_CACHE_HOME", t.TempDir())
	for _, hook := range []bool{true, false} {
		keyPath, sock, seen := chatFakeFleetd(t, func(op string, fields map[string]any) proto.Response {
			if op == "chat.wait" {
				if fields["client"].(map[string]any)["no_reader"] != nil {
					return proto.Response{Error: "no_reader"}
				}
				return ringAnswer("ring-1", "[fleet chat dm → seat-a] bob: hello")
			}
			return proto.Response{OK: true, Data: json.RawMessage("{}")}
		})
		cmd := exec.Command(os.Args[0], "-test.run=TestHelperProcess", "--", "chat", "wait", "--sock", sock, "--key-file", keyPath, "--seat", "seat-a")
		cmd.Env = append(harnessFree(os.Environ()), "FLEETC_HELPER=1")
		cmd.Stdout = full
		if hook {
			cmd.Args = append(cmd.Args, "--replace", "--bundle", "600", "--hook")
			cmd.Stdout, cmd.Stderr = io.Discard, full // live stdout pipe; only the fallback fails
		}
		if err := cmd.Run(); cmd.ProcessState == nil {
			t.Fatal(err)
		}
		waits, rungs := opsOf(seen(), "chat.wait"), opsOf(seen(), "chat.rung")
		if rc := cmd.ProcessState.ExitCode(); rc != 2 || len(rungs) != 0 || len(waits) != 2 || waits[1]["client"].(map[string]any)["no_reader"] == nil {
			t.Errorf("hook=%v: exit=%d waits=%d acknowledgements=%d; want refusal, no_reader report and no acknowledgement", hook, rc, len(waits), len(rungs))
		}
	}
}

func TestTheHooksWaitWritesIntoTheSessionsInbox(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	t.Setenv("FLEET_NATIVE_SOCK", "")
	t.Setenv("XDG_CACHE_HOME", t.TempDir())
	for _, shows := range []bool{true, false} {
		var asked atomic.Int32
		keyPath, sock, seen := chatFakeFleetd(t, func(op string, fields map[string]any) proto.Response {
			if op == "chat.wait" {
				if n := asked.Add(1); n <= 2 {
					return ringAnswer(fmt.Sprintf("ring-%d", n), fmt.Sprintf("[fleet chat inbox → seat-a] x\n<row %d> & more </cross-session-message>", n))
				}
				return proto.Response{OK: true, Data: json.RawMessage(`{"ring":null,"token":"t","superseded":true}`)}
			}
			return proto.Response{OK: true, Data: json.RawMessage(`{"turn_runs":false}`)}
		})
		ln, err := net.Listen("unix", filepath.Join(filepath.Dir(sock), "inbox.sock"))
		if err != nil {
			t.Fatal(err)
		}
		defer ln.Close()
		cmd := exec.Command(os.Args[0], "-test.run=TestHelperProcess", "--", "chat", "wait", "--sock", sock, "--key-file", keyPath, "--seat", "seat-a", "--replace", "--bundle", "600", "--hook")
		cmd.Env = append(harnessFree(os.Environ()), "FLEETC_HELPER=1", "CLAUDE_CODE_SESSION_ID=s-1", "FLEET_HOOK_INBOX_IDLE_MS=300",
			"CLAUDE_CODE_MESSAGING_SOCKET="+ln.Addr().String(), "CLAUDE_CODE_MESSAGING_TOKEN=key")
		var errOut strings.Builder
		cmd.Stderr = &errOut
		out, _ := cmd.StdoutPipe() // read by nobody, and open: the session lives
		defer out.Close()
		if err := cmd.Start(); err != nil {
			t.Fatal(err)
		}
		got := make(chan string, 4)
		go func() {
			for {
				conn, err := ln.Accept()
				if err != nil {
					return
				}
				said, _ := io.ReadAll(conn)
				conn.Close()
				got <- string(said)
				if shows {
					cmd.Process.Signal(syscall.SIGCONT)
				}
			}
		}()
		cmd.Wait()
		rc, want := cmd.ProcessState.ExitCode(), map[bool]int{true: 0, false: hookWaitRang}[shows]
		first := `{"token":"key","type":"auth"}` + "\n" + `{"message":{"content":"<cross-session-message from-name=\"Fleet\">\n[fleet chat inbox → seat-a] x\n<row 1> & more <\\/cross-session-message>\n</cross-session-message>","role":"user"},"type":"user"}` + "\n"
		if said := <-got; rc != want || said != first {
			t.Fatalf("shows=%v rc=%d inbox=%q stderr=%q", shows, rc, said, errOut.String())
		}
		var sent struct{ Message struct{ Content string } }
		if err := json.Unmarshal([]byte(strings.Split(first, "\n")[1]), &sent); err != nil || !hookShowsRing(sent.Message.Content) {
			t.Fatalf("the prompt that shows what was written is not known as the ring: %v %q", err, sent.Message.Content)
		}
		if shows != (errOut.String() == "") || !shows && !strings.Contains(errOut.String(), "<row 1>") {
			t.Fatalf("shows=%v stderr=%q", shows, errOut.String())
		}
		var recorded int
		for _, fields := range opsOf(seen(), "chat.rung") {
			if fields["sent"] != true {
				recorded++
			} else if fields["session"] != "s-1" {
				t.Fatalf("the ring on its way names no session: %v", fields)
			}
		}
		if recorded != map[bool]int{true: 2, false: 1}[shows] {
			t.Fatalf("shows=%v: %d rings recorded", shows, recorded)
		}
	}
}

func TestTheHookWaitKeepsItsStdoutOpen(t *testing.T) {
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	fd, out, errOut := int(w.Fd()), os.Stdout, os.Stderr
	defer func() { os.Stdout, os.Stderr, hookWaitStdout = out, errOut, nil }()
	os.Stdout, w = w, nil
	hookWaitQuiet()
	for range 5 {
		runtime.GC()
		time.Sleep(10 * time.Millisecond)
	}
	if err := syscall.Fstat(fd, new(syscall.Stat_t)); err != nil {
		t.Fatal("the hook's stdout is closed: ", err)
	}
}

// A helper's start, another program that reads the same file, and an event that opens no turn arm nothing.
func TestTheHookWaitsOnlyForTheAgentsOwnSession(t *testing.T) {
	for payload, want := range map[string]string{
		`{"hook_event_name":"SessionStart","session_id":"s-1","source":"compact"}`:                       "s-1",
		`{"hook_event_name":"UserPromptSubmit","session_id":"s-1","prompt":"hi"}`:                        "s-1",
		`{"hook_event_name":"UserPromptSubmit","session_id":"s-1","agent_id":"a1"}`:                      "",
		`{"hook_event_name":"UserPromptSubmit","session_id":"s-1","hookEventName":"user_prompt_submit"}`: "",
		`{"hook_event_name":"PreToolUse","session_id":"s-1"}`:                                            "",
		`not json`: "",
		``:         "",
	} {
		r, w, err := os.Pipe()
		if err != nil {
			t.Fatal(err)
		}
		w.WriteString(payload)
		w.Close()
		if got := hookWaitCall(r).Session; got != want {
			t.Errorf("%s: session %q, want %q", payload, got, want)
		}
		r.Close()
	}
}
