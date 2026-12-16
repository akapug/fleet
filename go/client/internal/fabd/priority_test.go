package fabd

import (
	"bytes"
	"strings"
	"testing"
)

func TestRunnerPriorityUsesAcceptedClass(t *testing.T) {
	for _, priority := range []any{nil, "", "p0", "normal", "background", "custom-class"} {
		doc := map[string]any{"job_id": "job-priority", "state": "RUNNING", "node": "node", "grant": 2}
		want := "-"
		if priority != nil {
			doc["priority"] = priority
			if priority != "" {
				want = priority.(string)
			}
		}
		t.Run(want, func(t *testing.T) {
			if row := RunnerRow(doc); !strings.Contains(row, "priority="+want+" job-priority") {
				t.Fatalf("status did not show the accepted class: %q", row)
			}
			var out bytes.Buffer
			lines := RunnerLines{JobID: "job-priority", Tip: "tip", W: &out}
			lines.See(doc)
			lines.See(doc)
			admission := "fab-run: node admission acquired (priority=" + want + " policy=fabd slots=- cores=2)"
			if strings.Count(out.String(), admission) != 1 {
				t.Fatalf("admission must show the class exactly once: %q", out.String())
			}
		})
	}
}
