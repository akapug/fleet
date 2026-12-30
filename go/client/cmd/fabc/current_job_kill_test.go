package main

import (
	"encoding/json"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/fabdtest"
)

func TestJobKillIsCancelAndHoldsToTheEnd(t *testing.T) {
	setupEnv(t, (&canned{t: t, jobID: "job_14953", project: "proj_env"}).handle)

	// kill prints the cancel state and exits zero. (Cancel prints its key on stderr by design, so stderr is not empty.)
	code, out, _ := captureLogCommand(t, "job", "kill", "job_14953")
	if code != 0 || !strings.Contains(out, "CANCELLED") {
		t.Errorf("job kill: code=%d out=%q", code, out)
	}

	// A job verb the client does not serve is still refused by the same word.
	code, _, stderr := captureLogCommand(t, "job", "nosuchverb", "job_14953")
	if code == 0 || !strings.Contains(stderr, "unknown verb") {
		t.Errorf("job nosuchverb: code=%d err=%q", code, stderr)
	}

	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "job.cancel" {
			return map[string]any{"ok": true, "unchanged": "job job_14953 had already ended: SUCCEEDED, exit 0; nothing was cancelled"}
		}
		return (&canned{t: t, jobID: "job_14953", project: "proj_env"}).handle(op, fields)
	})
	code, out, stderr = captureLogCommand(t, "kill", "job_14953")
	if code == 0 || strings.Contains(out, "SUCCEEDED") || !strings.Contains(stderr, "already ended") {
		t.Errorf("kill of an ended job: code=%d out=%q err=%q", code, out, stderr)
	}

	var seen []map[string]any
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "job.cancel" {
			seen = append(seen, fields)
			return map[string]any{"ok": true, "state": "CANCELLED"}
		}
		return (&canned{t: t, jobID: "job_14953", project: "proj_env"}).handle(op, fields)
	})
	if code := run([]string{"kill", "--reason", "superseded", "job_14953"}); code != 0 {
		t.Errorf("kill --reason: code=%d", code)
	}
	if len(seen) != 1 || seen[0]["reason"] != "superseded" {
		t.Errorf("kill --reason sent %+v, want one job.cancel carrying reason %q", seen, "superseded")
	}

	// The "=" form is the same call: bin/fabclient took it, so the client that answers the verb whole must too.
	seen = nil
	if code := run([]string{"kill", "--reason=superseded", "job_14953"}); code != 0 {
		t.Errorf("kill --reason=: code=%d", code)
	}
	if code := run([]string{"job", "cancel", "job_14953", "--reason=superseded"}); code != 0 {
		t.Errorf("job cancel --reason=: code=%d", code)
	}
	if len(seen) != 2 || seen[0]["reason"] != "superseded" || seen[1]["reason"] != "superseded" {
		t.Errorf("the = form sent %+v, want two job.cancel calls carrying reason %q", seen, "superseded")
	}

	seen = nil
	if code := run([]string{"job", "cancel", "--reason", "superseded", "job_14953"}); code != 0 {
		t.Errorf("job cancel --reason JOB: code=%d", code)
	}
	if len(seen) != 1 || seen[0]["job"] != "job_14953" || seen[0]["reason"] != "superseded" {
		t.Errorf("job cancel --reason JOB sent %+v, want one job.cancel for job_14953 carrying reason %q", seen, "superseded")
	}

	// `fab kill HOST JOB --reason TEXT` is the documented form: the host is dropped and the job the second word
	// names is the one cancelled with the reason.
	seen = nil
	if code := run([]string{"kill", "host-a", "job_14953", "--reason", "superseded"}); code != 0 {
		t.Errorf("kill HOST JOB --reason: code=%d", code)
	}
	if len(seen) != 1 || seen[0]["job"] != "job_14953" || seen[0]["reason"] != "superseded" {
		t.Errorf("kill HOST JOB --reason sent %+v, want one job.cancel for job_14953 carrying reason %q", seen, "superseded")
	}
}

// danger: refusal: a saved cancel looked refused while the node was down; a legacy kill must not claim an unconfirmed stop.
func TestSilentNodeCancelAndWithdrawal(t *testing.T) {
	const pending = "ends when alpha answers"
	for _, tc := range []struct {
		name        string
		argv        []string
		state, kind string
		replay      bool
		want        int
	}{
		{"cancel", []string{"job", "cancel", "job_16692"}, "", "", false, 0},
		{"replay", []string{"job", "cancel", "job_16692"}, "", "", true, 0},
		{"unconfirmed", []string{"kill", "alpha", "job_16692"}, "UNKNOWN", "", false, fabd.UnknownExit()},
		{"land", []string{"job", "kill", "job_16692"}, "CANCELLED", "LAND", true, fabd.UnknownExit()},
		{"confirmed", []string{"kill", "job_16692"}, "CANCELLED", "", false, 0},
	} {
		t.Run(tc.name, func(t *testing.T) {
			s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
				if op == "job.cancel" {
					reply := map[string]any{"ok": true, "state": "CANCEL_REQUESTED", "job": map[string]any{"job_id": fields["job"], "state": "CANCEL_REQUESTED", "cancel_pending": pending}}
					if !tc.replay {
						reply["cancel_pending"] = pending
					}
					return reply
				}
				return map[string]any{"ok": true, "job": fabdtest.Job(tc.state, map[string]any{"job_id": fields["job"], "kind": tc.kind, "terminal": tc.state != "UNKNOWN"})}
			})
			code, out, stderr := captureLogCommand(t, tc.argv...)
			if code != tc.want || out != "CANCEL_REQUESTED\n" || strings.Count(stderr, pending) != 1 || strings.Contains(stderr, "withdrawal UNKNOWN") != (tc.want != 0) {
				t.Errorf("code=%d out=%q err=%q", code, out, stderr)
			}
			calls := s.Seen()
			wantCalls := 1
			if tc.state != "" {
				wantCalls++
			}
			if len(calls) != wantCalls || calls[0].Op != "job.cancel" || tc.state != "" && calls[1].Op != "job.wait" {
				t.Errorf("calls=%+v", calls)
			}
		})
	}
}

func TestSilentNodeShowAndWait(t *testing.T) {
	const why = "its computer does not answer since 2026-12-29T09:31:00Z"
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "job.wait" && fields["seen_revision"] == float64(2) {
			return map[string]any{"ok": true, "job": fabdtest.Job("SUCCEEDED", map[string]any{"job_id": fields["job"], "revision": 3})}
		}
		revision := 1
		if fields["seen_revision"] != nil {
			revision = 2
		}
		return map[string]any{"ok": true, "job": fabdtest.Job("RUNNING", map[string]any{"job_id": fields["job"], "revision": revision, "terminal": false, "node": "alpha", "reason": why, "node_unread": map[string]any{"reason": why, "since_ms": 100}})}
	})
	code, out, stderr := captureLogCommand(t, "job", "show", "job_16692")
	if code != 0 || !json.Valid([]byte(out)) || strings.Count(out+stderr, why) != 1 || !strings.Contains(out, "since_ms") {
		t.Errorf("show code=%d out=%q err=%q", code, out, stderr)
	}
	code, out, stderr = captureLogCommand(t, "job", "wait", "job_16692", "--timeout", "5")
	if code != 0 || strings.Count(out+stderr, why) != 1 || !strings.Contains(stderr, "SUCCEEDED") {
		t.Errorf("wait code=%d out=%q err=%q", code, out, stderr)
	}
}
