package main

import (
	"encoding/json"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

func TestJobIDBesideJobIDAndFailedList(t *testing.T) {
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		switch op {
		case "job.get", "job.wait":
			return map[string]any{"ok": true, "job": fabdtest.Job("SUCCEEDED", map[string]any{"job_id": fields["job"], "revision": 2})}
		case "job.log":
			return map[string]any{"ok": true, "text": "cmVkIGZhaWwK", "next": 9, "eof": true}
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}
	})
	code, out, stderr := captureLogCommand(t, "job", "log", "job_fail000000000000000001")
	if code != 0 || !strings.Contains(out, "red fail") {
		t.Fatalf("job log: code=%d out=%q err=%q", code, out, stderr)
	}
	for _, verb := range []string{"get", "show", "wait"} {
		args := []string{"job", verb, "job_ok00000000000000000001"}
		if verb == "wait" {
			args = append(args, "--json") // the plain wait says the verdict, not the record
		}
		code, out, stderr = captureLogCommand(t, args...)
		var doc map[string]any
		if code != 0 || json.Unmarshal([]byte(out), &doc) != nil || doc["id"] != "job_ok00000000000000000001" || doc["job_id"] != doc["id"] {
			t.Fatalf("job %s: code=%d err=%q doc=%v", verb, code, stderr, doc)
		}
	}
}
