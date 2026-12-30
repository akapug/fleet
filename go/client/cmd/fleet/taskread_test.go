package main

import (
	"github.com/akapug/fleet/client/internal/testdir"
	"net"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestBareTaskShowReachesFleetdForItsUsage(t *testing.T) {
	dir := t.TempDir()
	socket := filepath.Join(dir, "s.sock")
	listener, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	listener.(*net.UnixListener).SetDeadline(time.Now().Add(15 * time.Second))
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))

	requests := make(chan map[string]any, 1)
	finished := make(chan error, 1)
	go func() {
		conn, err := listener.Accept()
		if err != nil {
			finished <- err
			return
		}
		defer conn.Close()
		conn.SetDeadline(time.Now().Add(5 * time.Second))
		var hello, request map[string]any
		err = proto.ReadFrame(conn, &hello)
		if err == nil {
			err = proto.WriteFrame(conn, map[string]any{"ok": true, "proto": proto.Version,
				"min_proto": proto.Version, "max_proto": proto.Version,
				"domain_id": "synthetic", "challenge": "synthetic"})
		}
		if err == nil {
			err = proto.ReadFrame(conn, &request)
		}
		if err == nil {
			requests <- request
			// fleetd's reader answers a bare show with the verb's usage on stderr and exit 2.
			err = proto.WriteFrame(conn, map[string]any{"ok": true, "data": map[string]any{
				"stdout": "", "stderr": "usage: fab task show <id> [--json] [--fresh]\n", "exit": 2}})
		}
		finished <- err
	}()

	got := serveTaskRead("show")(nil, routeCall{socket: socket, timeout: 5 * time.Second})
	if !got.served || got.exit != 2 || got.miss != nil {
		t.Fatalf("a bare show was declined instead of served: %+v", got)
	}
	request := <-requests
	if request["op"] != "task.show" {
		t.Fatalf("bare show sent %v, want task.show", request["op"])
	}
	if args, ok := request["args"].([]any); !ok || len(args) != 0 {
		t.Fatalf("bare show sent args %v, want none", request["args"])
	}
	if err := <-finished; err != nil {
		t.Fatal(err)
	}
}

// Both native verbs existed before the front routed them: bare `fab task` does not
// auto-promote, so only explicit children reach their handlers (and a parent not_yet row,
// when present, shadows missing children without blocking declared ones).
func TestNativeTaskPrioritiesAndHandoffOverrideTheShippedNotYetParent(t *testing.T) {
	loaded, err := readRoutes(testdir.Dir(t))
	if err != nil {
		t.Fatal(err)
	}
	for name, table := range map[string]*routeTable{"shipped": shippedTable(t), "loaded": loaded} {
		t.Run(name, func(t *testing.T) {
			if got := table.Routes["fab task"]; got != "" {
				t.Fatalf("bare fab task was auto-promoted to %q", got)
			}
			if !slices.Contains(table.Domains["task"].Reads, "fab task priorities") {
				t.Error("the task domain does not declare its priorities read")
			}
			for _, args := range [][]string{
				{"task", "priorities", "--all", "--json"},
				{"task", "handoff", "task/1", "peer", "--because", "next owner"},
			} {
				want := "fab task " + args[1]
				if table.Routes[want] != routeNew {
					t.Errorf("%s has no exact new route", want)
				}
				verb, route := table.route("fab", args)
				if verb != want || route != routeNew || table.door("fab", verb, route, args) != doorServe {
					t.Errorf("%q -> %q %q, want %s served", args, verb, route, want)
				}
				if _, ok := routeHandlers[want]; !ok {
					t.Errorf("%s has no native handler", want)
				}
				product, aliased, ok := table.aliasOf("", "fleet", args)
				if !ok || product != "fab" || !slices.Equal(aliased, args) {
					t.Errorf("fleet alias did not preserve the native call: %q %q %v", product, aliased, ok)
				}
				// Verify the guard sees the original hole: without the exact child,
				// neither the bare table nor a parent not_yet row may broaden task ownership.
				// Make the no-parent control explicit: the shipped census may
				// carry a retired parent pointer, exercised separately below.
				table.NotYet = map[string]notYetRow{}
				table.Retired = map[string]notYetRow{}
				delete(table.Routes, want)
				verb, route = table.route("fab", args)
				if verb != "" || route != routeNone || table.door("fab", verb, route, args) != doorUnknown {
					t.Errorf("missing child %s broadened task ownership: %q %q", want, verb, route)
				}
				table.NotYet = map[string]notYetRow{"fab task": {}}
				verb, route = table.route("fab", args)
				if verb != "fab task" || route != routeNotYet || table.door("fab", verb, route, args) != doorNotYet {
					t.Errorf("missing child %s did not expose its not_yet parent: %q %q", want, verb, route)
				}
				table.NotYet = map[string]notYetRow{}
				table.Retired = map[string]notYetRow{"fab task": {}}
				verb, route = table.route("fab", args)
				if verb != "fab task" || route != routeRetired || table.door("fab", verb, route, args) != doorRetired {
					t.Errorf("missing child %s did not expose its retired parent: %q %q", want, verb, route)
				}
				table.Retired = map[string]notYetRow{}
				table.Routes[want] = routeNew
			}
			for _, args := range [][]string{{"task"}, {"task", "assign", "task/1", "peer"}, {"task", "unknown"}} {
				verb, route := table.route("fab", args)
				if table.door("fab", verb, route, args) != doorUnknown {
					t.Errorf("unsupported task call was broadened: %q -> %q %q", args, verb, route)
				}
			}
		})
	}
}

func TestNativeTaskWritersReachFleetd(t *testing.T) {
	home, err := os.MkdirTemp("", "tw")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(home) })
	socket, captured, stop := fakeFleetdAuth(t, home)
	defer stop()
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))
	for _, args := range [][]string{{"add", "native task", "--act", "verify", "--due", "1d"},
		{"priorities", "--all", "--json"},
		{"handoff", "task/1", "peer", "--because", "next owner"},
		{"comment", "task/1", "native evidence"},
		{"close", "task/1", "--open-children-stay", "reason", "with spaces"},
		{"observed", "task/1", "--evidence", "native check"},
		{"close", "task/1"}, // Server owns missing reason and unsupported option refusals.
		{"close", "task/1", "--by-run", "run/1", "reason"},
		{"observed", "task/1", "--evidence", "check", "--screenshot", "capture.png"},
		{"observed", "task/1", "--evidence", "check", "--page", "https://example.test"},
		{"close", "task/1", "--", "--sock", "--key-file", "--timeout", "--help"},
		{"observed", "--evidence", "check", "--", "task/1", "--sock", "--key-file", "--timeout", "--help"}} {
		handler, ok := routeHandlers["fab task "+args[0]]
		if !ok {
			t.Fatalf("task %s has no native route handler", args[0])
		}
		got := handler(args[1:], routeCall{socket: socket, timeout: 5 * time.Second})
		if !got.served || got.miss != nil {
			t.Fatalf("task %s was not served: %+v", args[0], got)
		}
		_, request := captured.snapshot()
		if request["op"] != "task."+args[0] {
			t.Fatalf("wrong native operation: %v", request)
		}
		sent, ok := request["args"].([]any)
		if !ok || len(sent) != len(args)-1 {
			t.Fatalf("wrong native task args: %v", request)
		}
		for i, value := range sent {
			if value != args[i+1] {
				t.Fatalf("native task args changed: %v", request)
			}
		}
	}
}

func TestNativeTaskLifecycleRoutesAreForwardOnly(t *testing.T) {
	table, err := readRoutes(testdir.Dir(t))
	if err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{
		{"task", "close", "task/1", "reason"},
		{"task", "observed", "task/1", "--evidence", "check"},
		{"task", "close", "task/1", "--by-run", "run/1", "reason"},
		{"task", "observed", "task/1", "--evidence", "check", "--screenshot", "capture.png"},
		{"task", "observed", "task/1", "--evidence", "check", "--page", "https://example.test"},
		{"task", "close", "task/1", "--", "--sock", "--key-file", "--timeout", "--help"},
	} {
		verb, route := table.route("fab", args)
		if verb != "fab task "+args[1] || route != routeNew || table.door("fab", verb, route, args) != doorServe {
			t.Fatalf("native task call was not routed to its server: %q: %q %q", args, verb, route)
		}
		if _, ok := routeHandlers[verb]; !ok {
			t.Fatalf("native task call has no handler: %q", verb)
		}
	}
	for _, unknown := range []string{"assign", "unknown", "observed-typo"} {
		args := []string{"task", unknown, "task/1"}
		verb, route := table.route("fab", args)
		if table.door("fab", verb, route, args) == doorServe {
			t.Fatalf("unknown task verb was served: %q", args)
		}
		if _, ok := routeHandlers["fab task "+unknown]; ok {
			t.Fatalf("unknown task verb has a handler: %q", unknown)
		}
	}
}

// The control: with no seat key the front still declines, so runRouted answers not-yet rather than dialling.
func TestTaskReadWithoutASeatKeyIsDeclined(t *testing.T) {
	t.Setenv("FLEETD_KEY_FILE", "")
	os.Unsetenv("FLEETD_KEY_FILE")
	for _, verb := range []string{"show", "list", "close", "observed"} {
		got := serveTaskRead(verb)([]string{"task/1"}, routeCall{socket: filepath.Join(t.TempDir(), "absent.sock")})
		if got.served || got.miss != nil {
			t.Fatalf("%s with no key: %+v, want a plain decline", verb, got)
		}
	}
}

func runFleetTaskUnavailable(t *testing.T, entry, key, detail string, args ...string) (string, string, int) {
	t.Helper()
	home, err := os.MkdirTemp("", "task")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(home)
	socket := filepath.Join(home, "_global", "fleetd-front", "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(socket), 0700); err != nil {
		t.Fatal(err)
	}
	seen := frameFront(t, socket, `,"domain_id":"toy","challenge":"test"`, 1<<20, proto.Response{Error: "task_unavailable", Detail: detail})
	out, stderr, code := runEntry(t, home, entry, []string{"FLEETD_KEY_FILE=" + key}, append([]string{"task"}, args...)...)
	if call := <-seen; call.err != nil || string(call.req["op"]) != `"task.`+args[0]+`"` {
		t.Fatalf("unexpected operation %s: %v", call.req["op"], call.err)
	}
	return out, stderr, code
}

func TestFleetTaskUnavailable(t *testing.T) {
	table := testTable("new")
	table["aliases"] = map[string][]string{"fleet task": {"fab", "task"}}
	table["routes"] = map[string]string{"fab task list": "new", "fab task show": "new", "fab task add": "new"}
	table["domains"] = map[string]any{"task": map[string]any{"prefix": "fab task", "writer": "new", "reads": []string{"fab task list", "fab task show"}}}
	_, entry := plantPair(t, buildClient(t), table)
	key := writeSeatKey(t)
	const detail = "the native task record could not be read safely (causal chain ledger identity changed or truncated)"
	for _, args := range [][]string{{"list"}, {"show", "task/1"}, {"add", "paint the shed"}, {"list", "--json"}, {"add", "--", "--json"}} {
		t.Run(strings.Join(args, "_"), func(t *testing.T) {
			out, stderr, code := runFleetTaskUnavailable(t, entry, key, detail, args...)
			t.Logf("exit=%d stdout=%q stderr=%q", code, out, stderr)
			machine := slices.Equal(args, []string{"list", "--json"})
			product := "fleet"
			if machine {
				product = "fab" // Preserve the existing machine-mode diagnostic verbatim.
			}
			want := product + " task " + args[0] + ": task_unavailable: " + detail
			if code != 2 || out != "" || !strings.HasPrefix(stderr, want) {
				t.Fatal("lost the refusal")
			}
			if machine {
				if stderr != want+"\n" {
					t.Fatal("machine mode changed")
				}
			} else if !strings.Contains(stderr, "ask the operator") {
				t.Fatal("no next step")
			}
		})
	}
}

func TestFleetTaskUnavailableTransientVsCorrupt(t *testing.T) {
	table := testTable("new")
	table["aliases"] = map[string][]string{"fleet task": {"fab", "task"}}
	table["routes"] = map[string]string{"fab task list": "new", "fab task show": "new"}
	table["domains"] = map[string]any{"task": map[string]any{"prefix": "fab task", "writer": "new", "reads": []string{"fab task list", "fab task show"}}}
	_, entry := plantPair(t, buildClient(t), table)
	key := writeSeatKey(t)
	cases := []struct {
		name       string
		detail     string
		wantWarn   bool
		wantSubstr string
	}{
		{
			name:       "warming_after_new_version",
			detail:     "the task list is being read in after a new version, about 15 s; run it again",
			wantWarn:   false,
			wantSubstr: "being read in after a new version, about 15 s; run it again",
		},
		{
			name:       "busy_fold_lock",
			detail:     "the native task record could not be read safely (UNKNOWN: task record fold lock busy past read lock wait (1000ms); seat-a has held it since 2026-12-30T00:00:00Z (1.2s); run it again)",
			wantWarn:   false,
			wantSubstr: "fold lock busy",
		},
		{
			name:       "corrupt_ledger",
			detail:     "the native task record could not be read safely (causal chain ledger identity changed or truncated)",
			wantWarn:   true,
			wantSubstr: "keep the task files intact and ask the operator to verify the task record before retrying",
		},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			out, stderr, code := runFleetTaskUnavailable(t, entry, key, tc.detail, "list")
			if code != 2 || out != "" {
				t.Fatalf("code=%d out=%q stderr=%q, want exit 2 and empty stdout", code, out, stderr)
			}
			if !strings.Contains(stderr, tc.wantSubstr) {
				t.Fatalf("stderr=%q missing %q", stderr, tc.wantSubstr)
			}
			hasWarn := strings.Contains(stderr, "ask the operator to verify") || strings.Contains(stderr, "keep the task files intact")
			if hasWarn != tc.wantWarn {
				t.Fatalf("stderr=%q hasWarn=%v, want %v", stderr, hasWarn, tc.wantWarn)
			}
		})
	}
}
