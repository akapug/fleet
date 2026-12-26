package main

import (
	"fmt"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

// TestFabJobListSaysItIsCut: `fab job list --limit 2500` printed 200 jobs and not a word, so a reader took the
// newest 26 minutes for the day. fabd's reply names both cuts; the answer now passes them on, on stderr, and
// --before asks for the rest.
func TestFabJobListSaysItIsCut(t *testing.T) {
	list := func(reply map[string]any, argv ...string) (int, string, string, *fabdtest.Server) {
		reply["ok"] = true
		reply["jobs"] = []any{
			fabdtest.Job("SUCCEEDED", map[string]any{"job_id": "job_a"}),
			fabdtest.Job("SUCCEEDED", map[string]any{"job_id": "job_b"}),
		}
		s := setupEnv(t, func(string, map[string]any) map[string]any { return reply })
		code, out, errout := captureStdoutStderr(t, func() int { return run(append([]string{"job", "list"}, argv...)) })
		return code, out, errout, s
	}
	for _, c := range []struct {
		what  string
		reply map[string]any
		argv  []string
		want  string
	}{
		{"a page short of the limit", map[string]any{"next_before": 41}, []string{"--limit", "2500"}, "cut at 2 jobs, the most one answer holds (read.page_rows); older ones: --before 41"},
		{"a page with no limit asked", map[string]any{"next_before": 41}, nil, "--before 41"},
		{"the end of fabd's record", map[string]any{"next_before": nil, "held_since": 1797882980.5}, []string{"--limit", "2500"}, "submitted since 2026-12-21T19:56:21Z"},
		{"all that was asked, and more exist", map[string]any{"next_before": 41}, []string{"--limit", "2"}, "cut at 2 jobs, the --limit asked; older ones: --before 41"},
		{"every job there is", map[string]any{"next_before": nil}, []string{"--limit", "2500"}, ""},
	} {
		code, out, errout, _ := list(c.reply, c.argv...)
		if code != 0 || !strings.Contains(out, "job_b") || strings.Contains(out, "cut") {
			t.Fatalf("%s: code=%d out=%q", c.what, code, out)
		}
		if (c.want == "") != (errout == "") || !strings.Contains(errout, c.want) {
			t.Fatalf("%s: stderr %q, want %q", c.what, errout, c.want)
		}
	}
	code, _, _, s := list(map[string]any{}, "--before", "41")
	seen := s.Seen()
	if last := seen[len(seen)-1]; code != 0 || last.Op != "job.list" || fmt.Sprint(last.Fields["before"]) != "41" {
		t.Fatalf("--before 41: code=%d sent %v", code, last)
	}
	if code, _, errout, _ := list(map[string]any{}, "--before", "-1"); code == 0 || !strings.Contains(errout, "--before needs a positive row") {
		t.Fatalf("--before -1: code=%d %q", code, errout)
	}
}
