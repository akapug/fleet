package main

import (
	"encoding/json"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

func TestJobIDBesideJobIDAndFailedList(t *testing.T) {
	f1 := fabdtest.Job("FAILED", map[string]any{
		"job_id": "job_fail000000000000000001", "exit_code": 1,
		"serves": map[string]any{"seat": "fleet-demonc-qwen-2", "lane": "lane/demo"},
	})
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		switch op {
		case "job.list":
			return map[string]any{"ok": true, "jobs": []any{f1}}
		case "job.get", "job.wait":
			return map[string]any{"ok": true, "job": fabdtest.Job("SUCCEEDED", map[string]any{"job_id": fields["job"], "revision": 2})}
		case "job.log":
			return map[string]any{"ok": true, "text": "cmVkIGZhaWwK", "next": 9, "eof": true}
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}
	})
	code, out, stderr := captureLogCommand(t, "job", "list", "--failed", "--json")
	var listDoc struct {
		Jobs []map[string]any `json:"jobs"`
	}
	if code != 0 || !strings.Contains(stderr, "project proj_env") || json.Unmarshal([]byte(out), &listDoc) != nil || len(listDoc.Jobs) != 1 {
		t.Fatalf("job list --failed --json: code=%d err=%q out=%q", code, stderr, out)
	}
	r := listDoc.Jobs[0]
	if r["id"] != "job_fail000000000000000001" || r["job_id"] != r["id"] || r["lane"] != "lane/demo" || r["seat"] != "fleet-demonc-qwen-2" || r["log_cmd"] != "fab job log job_fail000000000000000001" {
		t.Fatalf("failed row = %v", r)
	}
	code, out, stderr = captureLogCommand(t, "job", "log", r["id"].(string))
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
