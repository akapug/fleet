package main

// A task write can commit after the front's read deadline. Use a fixture front,
// never a real task, to prove the route-selected budget and honest timeout text.
import (
	"encoding/json"
	"net"
	"os"
	"path/filepath"
	"strings"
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

func TestShippedTaskTimeoutsAreLeaseClassButOrdinaryReadsStayShort(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", "routes.json"))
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
