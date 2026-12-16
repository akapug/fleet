package fabd

import (
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/fabdtest"
	"github.com/akapug/fleet/client/internal/proto"
)

// A submit fabd refuses at its connection cap (BACKPRESSURE stream.max_connections_per_principal, before dispatch) is
// asked again with the same idempotency key and admits one job: 12-02 02:46Z keeper parts exited 2 there instead.
func TestASubmitRefusedAtTheConnectionCapIsAskedAgainOnce(t *testing.T) {
	saved := fullSleep
	var waited []time.Duration
	fullSleep = func(d time.Duration) { waited = append(waited, d) }
	t.Cleanup(func() { fullSleep = saved })
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": true, "job": "job_1"}
	})
	var refusals atomic.Int32
	s.RefuseHello(func() map[string]any {
		if refusals.Add(1) == 1 {
			return map[string]any{"ok": false, "error": "BACKPRESSURE",
				"detail": "stream.max_connections_per_principal: 64 open for this principal"}
		}
		return nil
	})
	request := proto.Request{Op: "job.submit", Fields: map[string]any{"key": "key-full-1", "argv": []string{"true"}}}
	reply, err := CallRetrying(testBinding(t, s), request, "key-full-1")
	if err != nil {
		t.Fatalf("a submit refused once at the cap must be admitted on its retry: %v", err)
	}
	if reply["job"] != "job_1" {
		t.Fatalf("reply %v", reply)
	}
	seen := s.Seen()
	if len(seen) != 1 || seen[0].Op != "job.submit" || seen[0].Fields["key"] != "key-full-1" {
		t.Fatalf("one submit with its own key reaches fabd, got %+v", seen)
	}
	if len(waited) != 1 || waited[0] != seconds(doorSetting(nil, "submit_full_backoff_s")) {
		t.Fatalf("one wait of client.submit_full_backoff_s, got %v", waited)
	}
}

// Past client.submit_full_attempts the refusal stands, and any other refusal is an answer at once.
func TestAFullRefusalPastItsAttemptsStands(t *testing.T) {
	saved := fullSleep
	fullSleep = func(time.Duration) {}
	t.Cleanup(func() { fullSleep = saved })
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any { return map[string]any{"ok": true} })
	var hellos atomic.Int32
	s.RefuseHello(func() map[string]any {
		hellos.Add(1)
		return map[string]any{"ok": false, "error": "BACKPRESSURE", "detail": "stream.max_connections"}
	})
	_, err := CallRetrying(testBinding(t, s), proto.Request{Op: "job.submit"}, "")
	if connectionsFull(err) == nil {
		t.Fatalf("the full refusal stands past its attempts: %v", err)
	}
	if got, want := int64(hellos.Load()), doorSetting(nil, "submit_full_attempts")+1; got != want {
		t.Fatalf("%d connections, want %d", got, want)
	}
}
