package main

import (
	"regexp"
	"strings"
	"testing"
)

// A figure the probe did not read, or read as a negative, is told in words: "mem=-MB" read as a number that went wrong.
func TestCapacityTellsAnUnreadFigureInWords(t *testing.T) {
	setupEnv(t, func(op string, _ map[string]any) map[string]any {
		if op != "capacity.read" {
			t.Fatalf("unexpected op %s", op)
		}
		return map[string]any{"ok": true, "queued": []any{}, "nodes": []any{
			map[string]any{"host": "fresh", "state": "UP", "free": map[string]any{"cores": 12},
				"probe": map[string]any{"load": 3.5, "mem_mb": nil, "disk_mb": -1, "stale_s": 5.351000070571899}, "reserve_cores": 0, "budget_cores": 12},
			map[string]any{"host": "known", "state": "UP", "free": map[string]any{"cores": 12},
				"probe": map[string]any{"load": 2, "mem_mb": 4096, "disk_mb": 0, "live_jobs": 1}, "reserve_cores": 0, "budget_cores": 12}}}
	})
	code, out, stderr := captureLogCommand(t, "capacity")
	if code != 0 {
		t.Fatalf("exit=%d stderr=%s", code, stderr)
	}
	for _, want := range []string{
		"  fresh probe load=3.5 age=5s; not measured yet: memory, disk\n",
		"  known probe load=2 mem=4096MB disk=0MB live=1\n",
	} {
		if !strings.Contains(out, want) {
			t.Errorf("no line %q in:\n%s", want, out)
		}
	}
	if m := regexp.MustCompile(`=-`).FindString(out); m != "" {
		t.Errorf("a figure reads as a bare dash:\n%s", out)
	}
}
