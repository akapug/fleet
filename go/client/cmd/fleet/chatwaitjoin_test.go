package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// chatFakeFleetd is one fleetd over a unix socket: it answers each op through `answer`, and `seen` hands back every
// request it read (the op and its top-level fields, the wire's flat shape).
func chatFakeFleetd(t *testing.T, answer func(op string, fields map[string]any) proto.Response) (keyPath, sock string, seen func() []map[string]any) {
	t.Helper()
	// A short name of its own, not t.TempDir(): a unix socket path is bounded (108 bytes), and a job's temporary root plus a
	// test's name overflowed it ("bind: invalid argument" in the push rung, 2026-12-01), as the sibling rigs know.
	dir, err := os.MkdirTemp("", "fwj-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	keyPath = filepath.Join(dir, "seat.json")
	keyDoc := `{"seed_hex":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f` +
		`202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f",` +
		`"public_key_hex":"335840a9ca2a7a62bcfb83e3df15933c7e091c2dfd9083c26d93a8c468058b9a"}`
	if err := os.WriteFile(keyPath, []byte(keyDoc), 0o600); err != nil {
		t.Fatal(err)
	}
	sock = filepath.Join(dir, "fleetd.sock")
	ln, err := net.Listen("unix", sock)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	var mu sync.Mutex
	var got []map[string]any
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go func(conn net.Conn) {
				defer conn.Close()
				var h map[string]any
				if proto.ReadFrame(conn, &h) != nil {
					return
				}
				_ = proto.WriteFrame(conn, proto.HelloAck{OK: true, MinProto: proto.Version, MaxProto: proto.Version,
					Server: "primary", DomainID: "test", Challenge: "00112233"})
				var r map[string]any
				if proto.ReadFrame(conn, &r) != nil {
					return
				}
				op, _ := r["op"].(string)
				fields := map[string]any{}
				for k, v := range r {
					if k != "op" && k != "auth" {
						fields[k] = v
					}
				}
				mu.Lock()
				got = append(got, map[string]any{"op": op, "fields": fields})
				mu.Unlock()
				_ = proto.WriteFrame(conn, answer(op, fields))
			}(c)
		}
	}()
	return keyPath, sock, func() []map[string]any {
		mu.Lock()
		defer mu.Unlock()
		return append([]map[string]any(nil), got...)
	}
}

// A seat a harness started can arm a wait before anything wrote its chat roster row (a vendor-CLI seat runs no
// SessionStart hook): fleetd answers no_roster (fleetd/chatread/ops.py wait_op). The wait then sends the join that
// `fleet chat join` sends, ONCE, and arms again. THE JOIN IS THE KEY'S OWN: its fields come from the one builder both
// verbs use (chatJoinFields), so the two cannot drift, and it names no seat: fleetd reads the identity from the key.
func TestASeatsOwnWaitAnsweredNoRosterJoinsOnceWithTheJoinVerbsRequest(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	t.Setenv("FLEET_AGENT_HARNESS", "vendor-cli")
	t.Setenv("FLEET_MODEL_BACKEND", "vendor-cli")
	t.Setenv("FLEET_MODEL_FAMILY", "cursor")
	t.Setenv("FLEET_MODEL_ID", "model-x")
	keyPath, sock, seen := chatFakeFleetd(t, func(op string, fields map[string]any) proto.Response {
		if op != "chat.join" {
			return proto.Response{OK: false, Error: "op_not_native"}
		}
		data, _ := json.Marshal(map[string]any{"lines": []string{"joined seat-a in rebuild"}, "rc": 0})
		return proto.Response{OK: true, Data: data}
	})
	join := func(op string, fields map[string]any) chatAnswer {
		resp, err := callOp(sock, keyPath, 2*time.Second, proto.Request{Op: op, Fields: fields})
		if err != nil || !resp.OK {
			t.Fatalf("%s: callOp = %+v, %v", op, resp, err)
		}
		data, err := chatAnswerOf(resp)
		if err != nil {
			t.Fatal(err)
		}
		return data
	}
	var said bytes.Buffer
	if !chatWaitNoRoster(true, "rebuild", false, join, &said) {
		t.Fatal("a seat's own wait that has not joined must arm again after its join")
	}
	got := seen()
	if len(got) != 1 || got[0]["op"] != "chat.join" {
		t.Fatalf("requests = %v, want one chat.join", got)
	}
	want := chatJoinFields("", "rebuild", "derived")
	if !reflect.DeepEqual(got[0]["fields"], want) {
		t.Fatalf("the wait's join = %v, the join verb's request = %v", got[0]["fields"], want)
	}
	runtime := want["runtime"].(map[string]any)
	for key, value := range map[string]string{"source": "self-reported", "backend": "vendor-cli", "agent_harness": "vendor-cli",
		"family": "cursor", "model": "model-x"} {
		if runtime[key] != value {
			t.Fatalf("runtime = %v, want %s=%s", runtime, key, value)
		}
	}
	if want["room"] != "rebuild" || want["room_source"] != "derived" {
		t.Fatalf("the wait's room is its derived home room: %v", want)
	}
	if _, named := want["seat"]; named {
		t.Fatal("a wait's join names no seat: the key is the identity")
	}
	if !bytes.Contains(said.Bytes(), []byte("joined seat-a in rebuild")) {
		t.Fatalf("the join's own lines are said on stderr: %q", said.String())
	}
	if chatWaitNoRoster(true, "rebuild", true, join, &said) {
		t.Fatal("one join per process: a wait answered no_roster again prints the refusal")
	}
	if n := len(seen()); n != 1 {
		t.Fatalf("after its join the wait sent %d request(s) more", n-1)
	}
}

// A wait for a seat the key does not prove, or from a shell that carries no FLEET_CHAT_NAME (a person's terminal, never a
// seat a harness started), prints the refusal as before and sends no join.
func TestAWaitForAnotherSeatOrFromABareShellPrintsTheRefusalAsBefore(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	calls := 0
	join := func(op string, fields map[string]any) chatAnswer {
		calls++
		return chatAnswer{}
	}
	var said bytes.Buffer
	if chatWaitNoRoster(false, "rebuild", false, join, &said) {
		t.Fatal("a wait that names a seat the key does not prove never joins")
	}
	t.Setenv("FLEET_CHAT_NAME", "")
	if chatWaitNoRoster(true, "rebuild", false, join, &said) {
		t.Fatal("a shell that carries no FLEET_CHAT_NAME is no seat's own conversation")
	}
	if calls != 0 || said.Len() != 0 {
		t.Fatalf("joins sent %d, said %q: the refusal is printed by the caller, as before", calls, said.String())
	}
}

func chatOps(seen []map[string]any) []string {
	ops := make([]string, 0, len(seen))
	for _, r := range seen {
		ops = append(ops, fmt.Sprint(r["op"]))
	}
	return ops
}

// THE MEASURED CASE (11-27: cursor and pi seats armed waits for days against a roster that never named them), end to end
// through the client itself: a seat a harness started whose chat roster row nothing wrote arms `fleet chat wait`. fleetd
// answers no_roster to the first ask; the wait sends one chat.join (the join verb's own request) and asks again; the second
// ask rings and the wait ends with its row. `--seat` naming the key's own seat is the fleet's own spelling of a wait.
// Before the cure the first refusal ended the wait with exit 2.
func TestASeatWithNoRosterRowJoinsOnceAndRingsThroughTheClient(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	t.Setenv("FLEET_AGENT_HARNESS", "vendor-cli")
	t.Setenv("FLEET_MODEL_BACKEND", "vendor-cli")
	t.Setenv("FLEET_NATIVE_SOCK", "")
	var waits atomic.Int32
	keyPath, sock, seen := chatFakeFleetd(t, func(op string, fields map[string]any) proto.Response {
		switch op {
		case "chat.wait":
			if waits.Add(1) == 1 {
				return proto.Response{OK: false, Error: "no_roster", Detail: "fleet chat wait for seat-a: this seat has no chat roster row"}
			}
			data, _ := json.Marshal(map[string]any{"ring": "ring-1", "line": "[fleet chat #rebuild -> seat-a] one row"})
			return proto.Response{OK: true, Data: data}
		case "chat.join":
			data, _ := json.Marshal(map[string]any{"lines": []string{"joined seat-a in rebuild"}, "rc": 0})
			return proto.Response{OK: true, Data: data}
		case "session.whoami":
			return proto.Response{OK: true, Data: json.RawMessage(`{"name":"seat-a"}`)}
		}
		return proto.Response{OK: true, Data: json.RawMessage("{}")}
	})
	out, errOut, rc := runCLI(t, "", "chat", "wait", "--seat", "seat-a", "--sock", sock, "--key-file", keyPath, "--timeout", "10")
	if rc != 0 || !strings.Contains(out, "one row") {
		t.Fatalf("rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	if ops := chatOps(seen()); strings.Join(ops, ",") != "chat.wait,session.whoami,chat.join,chat.wait,chat.rung" {
		t.Fatalf("requests = %v", ops)
	}
	if !strings.Contains(errOut, "joined seat-a in rebuild") {
		t.Fatalf("the join's own line is said on stderr: %q", errOut)
	}
}

// A wait for a seat the key does not prove joins nothing, and neither does a shell with no FLEET_CHAT_NAME (a person's
// terminal): fleetd's refusal is printed and the wait exits 2, as before the cure.
func TestAWaitForAnotherSeatOrFromABareShellIsRefusedAndJoinsNothing(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	t.Setenv("FLEET_NATIVE_SOCK", "")
	refusal := proto.Response{OK: false, Error: "no_roster", Detail: "fleet chat wait for seat-b: this seat has no chat roster row"}
	keyPath, sock, seen := chatFakeFleetd(t, func(op string, fields map[string]any) proto.Response {
		if op == "session.whoami" {
			return proto.Response{OK: true, Data: json.RawMessage(`{"name":"seat-a"}`)}
		}
		return refusal
	})
	for _, c := range []struct{ seat, chatName string }{{"seat-b", "seat-a"}, {"", ""}} {
		args := []string{"chat", "wait", "--sock", sock, "--key-file", keyPath, "--timeout", "10"}
		if c.seat != "" {
			args = append(args, "--seat", c.seat)
		}
		t.Setenv("FLEET_CHAT_NAME", c.chatName)
		before := len(seen())
		out, errOut, rc := runCLI(t, "", args...)
		if rc != 2 || out != "" || !strings.Contains(errOut, "no chat roster row") {
			t.Fatalf("%v: rc=%d stdout=%q stderr=%q", args[3:], rc, out, errOut)
		}
		var ops []string
		for _, r := range seen()[before:] {
			ops = append(ops, fmt.Sprint(r["op"]))
		}
		if want := "chat.wait"; c.seat != "" {
			if strings.Join(ops, ",") != "chat.wait,session.whoami" {
				t.Fatalf("%v: requests = %v", args[3:], ops)
			}
		} else if strings.Join(ops, ",") != want {
			t.Fatalf("%v: requests = %v", args[3:], ops)
		}
	}
}

// One join per process: a fleetd that keeps answering no_roster after the join gets no second join. The refusal is printed
// and the wait exits 2, as a wait that cannot get its row always did.
func TestAWaitAnsweredNoRosterAgainAfterItsJoinPrintsTheRefusalAndJoinsNoMore(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	t.Setenv("FLEET_MODEL_BACKEND", "vendor-cli")
	t.Setenv("FLEET_NATIVE_SOCK", "")
	keyPath, sock, seen := chatFakeFleetd(t, func(op string, fields map[string]any) proto.Response {
		if op == "chat.join" {
			return proto.Response{OK: true, Data: json.RawMessage(`{"lines":["joined seat-a"],"rc":0}`)}
		}
		return proto.Response{OK: false, Error: "no_roster", Detail: "fleet chat wait for seat-a: this seat has no chat roster row"}
	})
	out, errOut, rc := runCLI(t, "", "chat", "wait", "--sock", sock, "--key-file", keyPath, "--timeout", "10")
	if rc != 2 || out != "" || !strings.Contains(errOut, "no chat roster row") {
		t.Fatalf("rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	if ops := chatOps(seen()); strings.Join(ops, ",") != "chat.wait,chat.join,chat.wait" {
		t.Fatalf("requests = %v", ops)
	}
}
