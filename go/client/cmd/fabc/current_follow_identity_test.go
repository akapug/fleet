package main

import (
	"strings"
	"sync/atomic"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

func TestCurrentJobWaitRefusesForeignOrNamelessRecord(t *testing.T) {
	const asked = "job_cb6c7302932e30ac0c830fbd"
	const other = "job_6453c5136452300ed59f1bcd"
	for _, tc := range []struct {
		name   string
		record map[string]any
		named  string
	}{
		{"foreign job record", map[string]any{"job_id": other, "state": "FAILED", "exit_code": 17}, other},
		{"nameless record", map[string]any{"state": "FAILED", "exit_code": 17}, "no job id"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var calls atomic.Int32
			setupEnv(t, func(op string, fields map[string]any) map[string]any {
				if op != "job.wait" {
					return map[string]any{"ok": true}
				}
				n := calls.Add(1)
				doc := map[string]any{"revision": int(n), "node": "node-a", "terminal": n > 1}
				if n == 1 {
					doc["job_id"], doc["state"] = asked, "RUNNING"
				} else {
					for k, v := range tc.record {
						doc[k] = v
					}
				}
				return map[string]any{"ok": true, "job": doc}
			})
			code, _, stderr := captureLogCommand(t, "job", "wait", asked)
			if code != fabd.ExitUnknown {
				t.Fatalf("fab job wait exit = %d, want %d (stderr=%q)", code, fabd.ExitUnknown, stderr)
			}
			if !strings.Contains(stderr, asked) || !strings.Contains(stderr, tc.named) {
				t.Fatalf("stderr %q must name both %s and %s", stderr, asked, tc.named)
			}
		})
	}
}
