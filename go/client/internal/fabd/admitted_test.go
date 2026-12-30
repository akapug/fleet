package fabd

import (
	"context"
	"errors"
	"testing"
	"time"
)

// A connection refused as full was never dispatched, so every call is made again after a wait, a job read and an artifact
// fetch like a submit; any other refusal is fabd's answer and stands at once.
func TestACallRefusedAsFullIsMadeAgain(t *testing.T) {
	var waited []time.Duration
	saved := fullSleep
	fullSleep = func(_ context.Context, d time.Duration) error { waited = append(waited, d); return nil }
	t.Cleanup(func() { fullSleep = saved })
	pool := &Refused{Code: "BACKPRESSURE", Detail: "stream.max_connections"}
	mine := &Refused{Code: "BACKPRESSURE", Detail: "stream.max_connections_per_principal: principal=p held=64 limit=64"}
	for _, op := range []string{"job.get", "job.artifacts", "project.onboard"} {
		waited = nil
		calls := 0
		reply, err := resending(op, nil, func() (map[string]any, error) {
			calls++
			switch calls {
			case 1:
				return nil, pool
			case 2:
				return nil, mine
			}
			return map[string]any{"ok": true}, nil
		})
		if err != nil || reply["ok"] != true || calls != 3 || len(waited) != 2 {
			t.Fatalf("%s: reply %v, err %v, %d calls, waits %v", op, reply, err, calls, waited)
		}
	}
	denied := &Refused{Code: "DENIED", Detail: "no grant"}
	waited = nil
	if _, err := resending("job.get", nil, func() (map[string]any, error) { return nil, denied }); !errors.Is(err, denied) || len(waited) != 0 {
		t.Fatalf("a denied call: err %v, waits %v", err, waited)
	}
	calls := 0
	_, err := resending("job.get", nil, func() (map[string]any, error) { calls++; return nil, pool })
	if !errors.Is(err, pool) || calls != 7 {
		t.Fatalf("a fabd that stays full: err %v after %d calls, want the refusal after 7", err, calls)
	}
}
