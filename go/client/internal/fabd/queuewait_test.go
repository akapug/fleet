package fabd

import (
	"strings"
	"testing"
)

func TestQueueSummaryRequiresPlacementEvidence(t *testing.T) {
	for _, doc := range []map[string]any{{}, {"queue": nil}} {
		line := QueueSummary(doc)
		for _, want := range []string{"placement reason unknown", "queued age unknown", "next attempt unknown", "placement ETA unknown"} {
			if !strings.Contains(line, want) {
				t.Fatalf("missing %q in %q", want, line)
			}
		}
	}
	reason := "placement: a CPU pressure 18% exceeds 10%; b claims 24 + ask 24 exceed capacity 44; c is held"
	doc := map[string]any{"state": "ACCEPTED", "job_id": "job", "reason": reason,
		"queue": map[string]any{"waited_s": 100, "next_attempt_at": 230, "placement_eta_s": nil}}
	for _, line := range []string{QueueSummary(doc), RunnerRow(doc)} {
		for _, want := range []string{reason, "queued age 100s since submission", "next attempt not before epoch 230", "placement ETA unknown"} {
			if !strings.Contains(line, want) {
				t.Fatalf("missing %q in %q", want, line)
			}
		}
	}
}
