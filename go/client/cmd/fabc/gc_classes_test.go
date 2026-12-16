package main

import (
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

// task/12287: a per-class reap reading that NAMES its node, for every node, or says UNKNOWN for the ones it could not
// read. Three nodes carry data and one is unreadable; the unreadable one must appear as UNKNOWN, never be dropped or
// counted as zero, and the Python client (fabd/client.py gc_class_lines) prints the same line.
func TestCapacityNamesEveryNodesReapBytes(t *testing.T) {
	rows := []map[string]any{
		{"host": "a", "gc": map[string]any{"last_gc_classes": map[string]any{
			"cargo-src": []any{float64(2048), float64(3)}, "pip-http": []any{float64(0), float64(0)}}}},
		{"host": "b", "gc": map[string]any{"last_gc_classes": map[string]any{"docker": []any{float64(4956160), float64(1)}}}},
		{"host": "c", "gc": map[string]any{"last_gc_classes": map[string]any{"go-build": []any{float64(1024), float64(2)}}}},
		// d answered no pass: its record carries no class reading at all.
		{"host": "d", "gc": map[string]any{"reachable": false, "error": "d did not answer"}},
	}
	want := map[string]string{
		"a": "  a gc classes: cargo-src 2048 bytes in 3 tree(s); pip-http 0 bytes in 0 tree(s)",
		"b": "  b gc classes: docker 4956160 bytes in 1 tree(s)",
		"c": "  c gc classes: go-build 1024 bytes in 2 tree(s)",
		"d": "  d gc classes: UNKNOWN (no per-class reading in its last pass)",
	}
	for _, row := range rows {
		got := fabd.GcClassLines(row)
		if len(got) != 1 || got[0] != want[fabd.PyStr(row["host"])] {
			t.Fatalf("%s: got %q, want %q", fabd.PyStr(row["host"]), got, want[fabd.PyStr(row["host"])])
		}
	}
}

// A node with no record at all (gc nil) still reads UNKNOWN, named, unless it is the local executor.
func TestNoGcRecordStillReadsUnknown(t *testing.T) {
	got := fabd.GcClassLines(map[string]any{"host": "new", "gc": nil})
	if len(got) != 1 || got[0] != "  new gc classes: UNKNOWN (no per-class reading in its last pass)" {
		t.Fatalf("nil gc: got %q", got)
	}
	if lines := fabd.GcClassLines(map[string]any{"host": "local", "executor": "local", "gc": nil}); len(lines) != 0 {
		t.Fatalf("local executor owns no hot store: got %q", lines)
	}
}

// The capacity render prints each node's class line under its gc line, so a reader sees all four nodes.
func TestCapacityRenderPrintsEveryNodesClassLine(t *testing.T) {
	setupEnv(t, func(op string, _ map[string]any) map[string]any {
		if op != "capacity.read" {
			t.Fatalf("unexpected op %s", op)
		}
		node := func(host string, classes map[string]any) map[string]any {
			gc := map[string]any{"last_gc_line": "gc (every 3600s): rc 0: freed 0.0G",
				"last_gc_classes": classes}
			return map[string]any{"host": host, "state": "UP", "held": false,
				"free":    map[string]any{"cores": 1, "slots": 1},
				"running": map[string]any{"jobs": 0, "cores": 0},
				"probe":   map[string]any{"load": 0}, "slots": 1, "reserve_cores": 0, "budget_cores": 1, "gc": gc}
		}
		a := node("a", map[string]any{"cargo-src": []any{float64(2048), float64(3)}})
		b := node("b", map[string]any{"docker": []any{float64(5), float64(1)}})
		c := node("c", map[string]any{"go-build": []any{float64(1), float64(1)}})
		d := map[string]any{"host": "d", "state": "UP", "held": false, "free": map[string]any{"cores": 1, "slots": 1},
			"running": map[string]any{"jobs": 0, "cores": 0}, "probe": map[string]any{"load": 0},
			"slots": 1, "reserve_cores": 0, "budget_cores": 1,
			"gc": map[string]any{"reachable": false, "error": "d did not answer"}}
		return map[string]any{"ok": true, "nodes": []any{a, b, c, d}, "queued": []any{}}
	})
	code, out, stderr := captureLogCommand(t, "capacity")
	if code != 0 {
		t.Fatalf("exit=%d stderr=%s", code, stderr)
	}
	for _, want := range []string{
		"  a gc classes: cargo-src 2048 bytes in 3 tree(s)",
		"  b gc classes: docker 5 bytes in 1 tree(s)",
		"  c gc classes: go-build 1 bytes in 1 tree(s)",
		"  d gc classes: UNKNOWN (no per-class reading in its last pass)",
	} {
		if !strings.Contains(out, want) {
			t.Fatalf("missing %q in:\n%s", want, out)
		}
	}
}
