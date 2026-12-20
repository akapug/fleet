package fabd

import (
	"errors"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

// A follow of one job takes only that job's record as its answer. A transport that hands a follow another job's
// record (a stream demuxed wrong, a broker relaying the wrong reply, a fabd answering the wrong row) must end the
// follow UNKNOWN naming both ids, never with the other job's state or exit code.
//
// Exercised through FollowSeeing (the composed follow entry point) so this test remains valid both before and after
// waitmux layers under FollowSeeing/FollowSeeingVia.
func TestFollowTakesOnlyItsOwnJobsRecord(t *testing.T) {
	const asked = "job_cb6c7302932e30ac0c830fbd"
	const other = "job_6453c5136452300ed59f1bcd"
	for _, tc := range []struct {
		name   string
		record map[string]any
		named  string
	}{
		{"another job's terminal record", map[string]any{"job_id": other, "state": "FAILED", "exit_code": 17}, other},
		{"a record naming no job", map[string]any{"state": "FAILED", "exit_code": 17}, "no job id"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			var calls atomic.Int32
			s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
				if op != "job.wait" {
					return okReply(nil)
				}
				n := calls.Add(1)
				if got := fields["job"]; got != asked {
					t.Errorf("job.wait asked about %v, want %s", got, asked)
				}
				doc := map[string]any{"revision": int(n), "node": "node-a", "terminal": n > 1}
				if n == 1 {
					doc["job_id"], doc["state"] = asked, "RUNNING"
				} else {
					for k, v := range tc.record {
						doc[k] = v
					}
				}
				return okReply(map[string]any{"job": doc})
			})
			var seen []string
			job, err := FollowSeeing(testBinding(t, s), "p", asked, true, func(doc map[string]any) {
				seen = append(seen, Str(doc["job_id"]))
			})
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
				t.Fatalf("see observed %v, want only the first %s record", seen, asked)
			}
		})
	}
}
