package main

// A task write can commit after the front's read deadline. Use a fixture front,
// never a real task, to prove the route-selected budget and honest timeout text.
import (
	"encoding/json"
	"github.com/akapug/fleet/client/internal/testdir"
	"net"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

func delayedTaskFront(t *testing.T, root string, delay time.Duration) func() {
	t.Helper()
	path := filepath.Join(root, "_global", "fleetd-front", "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(path), 0700); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	stop, done := make(chan struct{}), make(chan struct{})
	go func() {
		defer close(done)
		conn, err := ln.Accept()
		if err != nil {
			return
		}
		ln.Close()
		defer conn.Close()
		conn.SetDeadline(time.Now().Add(5 * time.Second))
		var hello, req map[string]any
		if proto.ReadFrame(conn, &hello) != nil {
			return
		}
		if proto.WriteFrame(conn, map[string]any{"ok": true, "proto": proto.Version,
			"min_proto": proto.Version, "max_proto": proto.Version,
			"domain_id": "fixture", "challenge": "fixture"}) != nil {
			return
		}
		if proto.ReadFrame(conn, &req) != nil {
			return
		}
		select {
		case <-time.After(delay):
			proto.WriteFrame(conn, map[string]any{"ok": true, "data": map[string]any{
				"stdout": "fixture applied\n", "stderr": "", "exit": 0}})
		case <-stop:
		}
	}()
	return func() { close(stop); ln.Close(); <-done }
}

// sizeHeldRegexp matches the part of the slow read's line that names what held it: the answer's size and the rate
// it arrived at ("... answered after 150ms with 45 B (300.0 B/s)"), never a bare "0 B".
var sizeHeldRegexp = regexp.MustCompile(`answered after .* with [1-9][0-9]*(\.[0-9]+)? (B|KiB|MiB) \([1-9][0-9]*(\.[0-9]+)? (B|KiB|MiB)/s\)`)

func taskDeadlineTable(writeMS int) map[string]any {
	table := testTable("new")
	table["routes"] = map[string]string{"fab task comment": "new", "fab task show": "new", "fab task list": "new"}
	table["domains"] = map[string]any{"task": map[string]any{"prefix": "fab task", "writer": "new",
		"reads": []string{"fab task show", "fab task list"}, "written_by": []string{"fab task comment"}}}
	service := table["services"].(map[string]any)["fleetd"].(map[string]any)
	service["timeout_ms"] = 20
	service["verb_timeout_ms"] = map[string]int{"fab task comment": writeMS, "fab task list --all-projects": 500}
	return table
}

func TestTaskDeadlineUsesRoutedBudgetAndNamesUncertainWrites(t *testing.T) {
	client := buildClient(t)
	for _, tc := range []struct {
		name          string
		args          []string
		writeMS, exit int
		message       string
	}{
		{"write budget", []string{"task", "comment", "task/1", "fixture"}, 500, 0, ""},
		{"whole fleet budget", []string{"task", "list", "--all-projects"}, 500, 0, ""},
		{"ordinary show stays short", []string{"task", "show", "task/1"}, 500, 2, "deadline 0.02s passed"},
		{"ordinary list stays short", []string{"task", "list"}, 500, 2, "deadline 0.02s passed"},
		{"terminator is not a selector", []string{"task", "list", "--", "--all-projects"}, 500, 2, "deadline 0.02s passed"},
		{"expired write is uncertain", []string{"task", "comment", "task/1", "fixture"}, 40, 2, "write may have applied"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			_, entry := plantPair(t, client, taskDeadlineTable(tc.writeMS))
			home, err := os.MkdirTemp("", "td")
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { os.RemoveAll(home) })
			stop := delayedTaskFront(t, home, 100*time.Millisecond)
			defer stop()
			out, stderr, code := runEntry(t, home, filepath.Join(filepath.Dir(entry), "fab"),
				[]string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}, tc.args...)
			if code != tc.exit || tc.message != "" && !strings.Contains(stderr, tc.message) {
				t.Fatalf("code=%d out=%q stderr=%q; want exit %d and %q", code, out, stderr, tc.exit, tc.message)
			}
			if tc.exit == 0 && out != "fixture applied\n" {
				t.Fatalf("missing fixture result: %q %q", out, stderr)
			}
			if tc.name == "expired write is uncertain" && (!strings.Contains(stderr, "deadline 0.04s passed") || !strings.Contains(stderr, "NOT retried")) {
				t.Fatalf("write deadline must name its bound and no retry: %q", stderr)
			}
			if tc.args[1] != "comment" && strings.Contains(stderr, "write may have applied") {
				t.Fatalf("read was called a write: %q", stderr)
			}
		})
	}
}

func slowReadFront(t *testing.T, root string, delay time.Duration, answerOnward int) (func(), func() int) {
	t.Helper()
	path := filepath.Join(root, "_global", "fleetd-front", "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(path), 0700); err != nil {
		t.Fatal(err)
	}
	_ = os.Remove(path)
	ln, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	var mu sync.Mutex
	dials := 0
	stop, done := make(chan struct{}), make(chan struct{})
	go func() {
		defer close(done)
		for i := range 2 {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			mu.Lock()
			dials++
			mu.Unlock()
			conn.SetDeadline(time.Now().Add(5 * time.Second))
			var hello, req map[string]any
			if proto.ReadFrame(conn, &hello) != nil {
				conn.Close()
				continue
			}
			if proto.WriteFrame(conn, map[string]any{"ok": true, "proto": proto.Version,
				"min_proto": proto.Version, "max_proto": proto.Version,
				"domain_id": "fixture", "challenge": "fixture"}) != nil {
				conn.Close()
				continue
			}
			if proto.ReadFrame(conn, &req) != nil {
				conn.Close()
				continue
			}
			if i < answerOnward {
				go func(c net.Conn) {
					select {
					case <-time.After(delay):
					case <-stop:
					}
					c.Close()
				}(conn)
				continue
			}
			proto.WriteFrame(conn, map[string]any{"ok": true, "data": map[string]any{
				"stdout": "fixture applied\n", "stderr": "", "exit": 0}})
			conn.Close()
		}
	}()
	return func() { close(stop); ln.Close(); <-done }, func() int { mu.Lock(); defer mu.Unlock(); return dials }
}

func TestSlowReadIsAskedOnceMoreWithALongerDeadlineAndWriteIsNeverSentTwice(t *testing.T) {
	client := buildClient(t)
	_, entry := plantPair(t, client, taskDeadlineTable(500))
	home, err := os.MkdirTemp("", "td")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(home) })
	entryPath := filepath.Join(filepath.Dir(entry), "fab")
	keyEnv := "FLEETD_KEY_FILE=" + writeSeatKey(t)
	ledger := filepath.Join(home, "_global", "fleetd-front", "hooks-unanswered.jsonl")

	// A read that ran into its 20 ms budget: the route asks once more with a longer
	// one, this front answers it, and the read returns its answer with exit 0.
	stop, dials := slowReadFront(t, home, 150*time.Millisecond, 1)
	out, stderr, code := runEntry(t, home, entryPath, []string{keyEnv}, "task", "list")
	stop()
	if code != 0 {
		t.Fatalf("read ran into its deadline and was asked once more: code=%d out=%q stderr=%q", code, out, stderr)
	}
	if out != "fixture applied\n" {
		t.Fatalf("missing fixture result: %q %q", out, stderr)
	}
	if strings.Contains(stderr, "write may have applied") {
		t.Fatalf("read was called a write: %q", stderr)
	}
	if n := dials(); n != 2 {
		t.Fatalf("read took %d dials, want 2 (the first try and the one longer ask)", n)
	}
	if !strings.Contains(stderr, "ran past its") || !strings.Contains(stderr, "task list") {
		t.Fatalf("a read answered on the one longer ask must say in one line what held it: %q", stderr)
	}
	if !sizeHeldRegexp.MatchString(stderr) {
		t.Fatalf("the slow read's line must name what held it (the answer's size and the rate), not only how long it "+
			"waited: %q", stderr)
	}
	// No ledger row: the second ask answered, so this was never a true no-answer.
	if _, err := os.Stat(ledger); !os.IsNotExist(err) {
		t.Fatalf("answered read wrote a ledger row: %v", err)
	}

	// A write in the same case is never sent twice: this front answers nothing, so
	// the write runs into its deadline once and says so — one dial, no second send —
	// and the ledger still records the true no-answer. Its budget is the lease class
	// (500 ms), past the front's 150 ms answer, so the write is the one that stalls.
	stop, dials = slowReadFront(t, home, 600*time.Millisecond, 1<<30)
	out, stderr, code = runEntry(t, home, entryPath, []string{keyEnv}, "task", "comment", "task/1", "fixture")
	stop()
	if code != 2 || !strings.Contains(stderr, "write may have applied") || !strings.Contains(stderr, "NOT retried") {
		t.Fatalf("expired write must say it may have applied and was not retried: code=%d out=%q stderr=%q", code, out, stderr)
	}
	if strings.Contains(out, "fixture applied") {
		t.Fatalf("write was sent again and answered: %q", out)
	}
	if n := dials(); n != 1 {
		t.Fatalf("write took %d dials, want 1: a write is never sent twice", n)
	}
	raw, err := os.ReadFile(ledger)
	if err != nil {
		t.Fatalf("true no-answer must still reach the ledger: %v", err)
	}
	if !strings.Contains(string(raw), "route_no_answer") {
		t.Fatalf("ledger row must name route_no_answer: %q", raw)
	}
	// The row also says how long the call waited: hookcount.Begin, wired on the routed path by this patch, is what
	// fills waited_ms, and before it every route_no_answer row carried none.
	lines := strings.Split(strings.TrimSpace(string(raw)), "\n")
	var row struct {
		WaitedMs *int64 `json:"waited_ms"`
	}
	if err := json.Unmarshal([]byte(lines[len(lines)-1]), &row); err != nil {
		t.Fatalf("ledger row must parse: %v %q", err, raw)
	}
	if row.WaitedMs == nil || *row.WaitedMs <= 0 {
		t.Fatalf("ledger row must say how long the call waited (waited_ms): %q", raw)
	}

	stop, dials = slowReadFront(t, home, time.Minute, 1<<30)
	out, stderr, code = runEntry(t, home, entryPath, []string{keyEnv}, "task", "list")
	stop()
	if code != 2 || !strings.Contains(stderr, "asked once more with a 10s deadline and still no answer") {
		t.Fatalf("a read whose longer ask also fails must say so: code=%d out=%q stderr=%q", code, out, stderr)
	}
	if strings.Contains(out, "fixture applied") {
		t.Fatalf("read was answered by a front that sat on it: %q", out)
	}
	if n := dials(); n != 2 {
		t.Fatalf("read took %d dials, want 2 (the first try and the one longer ask)", n)
	}
	raw, err = os.ReadFile(ledger)
	if err != nil {
		t.Fatalf("a read that got no answer must reach the ledger: %v", err)
	}
	lines = strings.Split(strings.TrimSpace(string(raw)), "\n")
	var last struct {
		WaitedMs *int64 `json:"waited_ms"`
		Detail   string `json:"detail"`
	}
	if err := json.Unmarshal([]byte(lines[len(lines)-1]), &last); err != nil {
		t.Fatalf("ledger row must parse: %v %q", err, raw)
	}
	if last.WaitedMs == nil || *last.WaitedMs < 10_000 {
		t.Fatalf("the ledger row must say how long the call REALLY waited, the first try's budget plus the one "+
			"longer ask, not a mark spent before the retry: waited_ms=%v detail=%q", last.WaitedMs, last.Detail)
	}
}

func TestShippedTaskTimeoutsAreLeaseClassButOrdinaryReadsStayShort(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join(testdir.Dir(t), "routes.json"))
	if err != nil {
		t.Fatal(err)
	}
	var table struct {
		Services map[string]struct {
			Timeout int            `json:"timeout_ms"`
			Verbs   map[string]int `json:"verb_timeout_ms"`
		} `json:"services"`
	}
	if err := json.Unmarshal(raw, &table); err != nil {
		t.Fatal(err)
	}
	service := table.Services["fleetd"]
	for _, verb := range []string{"add", "claim", "comment", "close", "observed", "update", "report", "handoff", "list --all-projects"} {
		if got := time.Duration(service.Verbs["fab task "+verb]) * time.Millisecond; got != workLeaseTimeout {
			t.Errorf("task %s budget=%s, want existing lease class %s", verb, got, workLeaseTimeout)
		}
	}
	for _, verb := range []string{"show", "list", "priorities"} {
		if service.Verbs["fab task "+verb] != 0 {
			t.Errorf("ordinary task %s must retain service read budget", verb)
		}
	}
}
