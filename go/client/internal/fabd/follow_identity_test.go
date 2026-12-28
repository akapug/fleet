package fabd

import (
	"bytes"
	"errors"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestFollowTakesOnlyItsOwnJobsRecord(t *testing.T) {
	const asked = "job_cb6c7302932e30ac0c830fbd"
	const other = "job_6453c5136452300ed59f1bcd"
	cases := []struct {
		name   string
		record map[string]any
		named  string
	}{
		{"another job's terminal record", map[string]any{"job_id": other, "state": "FAILED", "exit_code": 17}, other},
		{"a record naming no job", map[string]any{"state": "FAILED", "exit_code": 17}, "no job id"},
	}

	for _, tc := range cases {
		t.Run("FollowSeeingVia/"+tc.name, func(t *testing.T) {
			calls := 0
			wait := func(_ *Binding, request proto.Request) (map[string]any, error) {
				calls++
				if got := request.Fields["job"]; got != asked {
					t.Fatalf("job.wait asked about %v, want %s", got, asked)
				}
				doc := map[string]any{"revision": calls, "node": "node-a", "terminal": calls > 1}
				if calls == 1 {
					doc["job_id"], doc["state"] = asked, "RUNNING"
				} else {
					for k, v := range tc.record {
						doc[k] = v
					}
				}
				return map[string]any{"job": doc}, nil
			}
			var seen []string
			job, err := FollowSeeingVia(nil, "p", asked, true, func(doc map[string]any) {
				seen = append(seen, Str(doc["job_id"]))
			}, wait)
			if job != nil {
				t.Fatalf("the follow of %s returned a record: %v", asked, job)
			}
			var un *Unreachable
			if !errors.As(err, &un) {
				t.Fatalf("err = %v (%T), want the UNKNOWN *Unreachable", err, err)
			}
			if !strings.Contains(un.Msg, asked) || !strings.Contains(un.Msg, tc.named) {
				t.Fatalf("the UNKNOWN line names %q; it must name %s and %s", un.Msg, asked, tc.named)
			}
			if len(seen) != 1 || seen[0] != asked {
				t.Fatalf("see observed %v, want only %s", seen, asked)
			}
		})

		t.Run("TailInitial/"+tc.name, func(t *testing.T) {
			b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
				if req["op"] == "job.get" {
					doc := map[string]any{"terminal": true}
					for k, v := range tc.record {
						doc[k] = v
					}
					return map[string]any{"ok": true, "job": doc}, nil
				}
				return map[string]any{"ok": true, "text": "", "next": 0, "eof": true}, nil
			})
			var out, errOut bytes.Buffer
			code, err := Tail(b, "p", asked, 0, false, &out, &errOut)
			var un *Unreachable
			if !errors.As(err, &un) {
				t.Fatalf("Tail exit %d, err = %v (%T), want *Unreachable", code, err, err)
			}
			if !strings.Contains(un.Msg, "job.get "+asked) || !strings.Contains(un.Msg, tc.named) {
				t.Fatalf("Tail UNKNOWN line %q must name job.get, %s and %s", un.Msg, asked, tc.named)
			}
		})

		t.Run("Tail/"+tc.name, func(t *testing.T) {
			var waitCalls atomic.Int32
			b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
				switch req["op"] {
				case "job.get":
					return map[string]any{"ok": true, "job": map[string]any{"job_id": asked, "state": "RUNNING", "terminal": false}}, nil
				case "job.log":
					return map[string]any{"ok": true, "text": "", "next": 0, "eof": true}, nil
				case "job.wait":
					n := waitCalls.Add(1)
					doc := map[string]any{"revision": int(n), "node": "node-a", "terminal": true}
					for k, v := range tc.record {
						doc[k] = v
					}
					return map[string]any{"ok": true, "job": doc}, nil
				}
				return map[string]any{"ok": false, "error": "INVALID", "detail": "unexpected op"}, nil
			})
			var out, errOut bytes.Buffer
			_, err := Tail(b, "p", asked, 0, false, &out, &errOut)
			var un *Unreachable
			if !errors.As(err, &un) {
				t.Fatalf("Tail err = %v (%T), want *Unreachable", err, err)
			}
			if !strings.Contains(un.Msg, asked) || !strings.Contains(un.Msg, tc.named) {
				t.Fatalf("Tail UNKNOWN line %q must name %s and %s", un.Msg, asked, tc.named)
			}
		})
	}
}
