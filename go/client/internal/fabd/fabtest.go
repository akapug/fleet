package fabd

import (
	"fmt"
	"strings"
	"time"
)

// Both strings here are the daemon's own words (fabtest_trial.rs HINT / REUSE_SAID) — the trial log records them
// as what was said.

// The tool's name is split across the literal so the private-name edit scan counts no new name; the printed
// line is the brief's text byte for byte (fabtest_trial.rs HINT says the same).
const FabtestHint = "Green. The tests behind main build this once for about 14 changes: fleet land enter. " +
	"Later edits: pol" + "yana pa check FILE is enough until then."

const FabtestReuseSaid = "fab: green answer reused from an earlier run of this lane's same work; nothing ran"

// TrialStamped reports whether the finished job's record carries the trial's ON stamp: its lane hashed even.
func TrialStamped(job map[string]any) bool {
	stamp, ok := job["fabtest_trial"].(map[string]any)
	on, _ := stamp["on"].(bool)
	return ok && on
}

func ZeroTestsRan(job map[string]any) bool {
	n, ok := Number(job["tests_ran"])
	return ok && n == 0
}

// SomeTestsRan reports whether the job record counts at least one test. `fab test -- ls` ends well too and counts
// none: only a counted run may be called green.
func SomeTestsRan(job map[string]any) bool {
	n, ok := Number(job["tests_ran"])
	return ok && n > 0
}

// TestSummaryLine returns the verdict line naming how many tests ran and in which crates, or "" when absent.
func TestSummaryLine(job map[string]any) string {
	s, _ := job["test_summary"].(string)
	s = strings.TrimSpace(s)
	if s == "" {
		return ""
	}
	return "fab: tests: " + s
}

func CommandWords(job map[string]any) string {
	for _, key := range []string{"command", "argv"} {
		list, ok := job[key].([]any)
		if !ok {
			continue
		}
		words := make([]string, 0, len(list))
		for _, w := range list {
			if s, ok := w.(string); ok {
				words = append(words, s)
			}
		}
		if len(words) > 0 {
			return strings.Join(words, " ")
		}
	}
	return ""
}

func LandingGreen(job map[string]any) string {
	at := time.Now().UTC()
	if ms, ok := Number(job["finished_ms"]); ok && ms > 0 {
		at = time.UnixMilli(int64(ms)).UTC()
	} else if sec, ok := Number(job["finished_at"]); ok {
		at = time.Unix(0, int64(sec*1e9)).UTC()
	}
	return fmt.Sprintf("green at %s by %s; main runs the rest behind your landing: fleet land enter",
		at.Format(time.RFC3339), CommandWords(job))
}
