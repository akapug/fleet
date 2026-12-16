package main

import (
	"strings"
	"testing"
)

// fabd notes an exact core ask past its kind's learned use (fabd/kinduse.py advise) on the submit reply; the native
// client prints it as one warning line, even when quiet, and sends the ask as given (tests/fabd/test_exact_ask_note.py
// ClientLine is client.py's half).
func TestExactAskNoteIsOneWarningLineAndTheAskStands(t *testing.T) {
	const note = "exact ask: kind abc asks 16 cores and used at most 2 over 5 runs"
	for _, withNote := range []bool{true, false} {
		repo := makeGitRepo(t)
		c := &canned{t: t, jobID: "job_ask", project: "proj_env"}
		s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
			reply := c.handle(op, fields)
			if op == "job.submit" && withNote {
				reply["ask_note"] = note
			}
			return reply
		})
		said, code := captureStderr(t, []string{"test", "--repo", repo, "--quiet", "--detach", "--no-supersede",
			"--cores", "16:16", "--", "cargo", "fmt"})
		if code != 0 {
			t.Fatalf("exit=%d: %s", code, said)
		}
		var lines []string
		for _, line := range strings.Split(said, "\n") {
			if strings.Contains(line, "exact ask") {
				lines = append(lines, line)
			}
		}
		if want := map[bool]int{true: 1, false: 0}[withNote]; len(lines) != want || (withNote && lines[0] != "fab: WARNING: "+note) {
			t.Fatalf("note=%v: warning lines %q", withNote, lines)
		}
		for _, request := range s.Seen() {
			if request.Op != "job.submit" {
				continue
			}
			resources, _ := request.Fields["resources"].(map[string]any)
			if resources["cpu_millicores"] != float64(16000) || resources["cpu_min_millicores"] != float64(16000) {
				t.Fatalf("the ask was not sent as given: %v", resources)
			}
		}
	}
}
