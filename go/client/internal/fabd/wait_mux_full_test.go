package fabd

import (
	"context"
	"net"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// fabd refuses a job.wait.mux opener after a good hello when its wait pool is full (fleetd-fab serve_wait_mux:
// stream.max_connections). That is connection admission, as a full hello is: the follow of an admitted job rides
// it out within its patience, as it does a full member wait (TestWaitMuxFollowRidesThroughAFullFabd). Any other
// refusal of the opener (TestWaitMuxLegacyAndRefusals, refused-opener) or of a member wait
// (TestWaitMuxLateMemberCancelAndReconnect) stays fabd's answer.
func TestWaitMuxFullRefusalIsNoAnswer(t *testing.T) {
	t.Cleanup(SetRetryDelays([]time.Duration{time.Millisecond}))
	t.Cleanup(SetReconnectDraw(func(time.Duration) time.Duration { return time.Millisecond }))
	t.Setenv(PatienceEnv, "30")
	full := map[string]any{"ok": false, "error": "BACKPRESSURE", "detail": "stream.max_connections"}
	b := newFakeDoor(t, nil).binding
	if err := b.EnableWaitMux("proj"); err != nil {
		t.Fatal(err)
	}
	var opens atomic.Int32
	deadline := time.Now().Add(10 * time.Second)
	var bridges atomic.Int32
	stop := serveFollowerPeer(t, deadline, &bridges, func(conn net.Conn, done <-chan struct{}) {
		if !followerHello(t, conn, okReply(map[string]any{"features": []string{"job-wait-mux/1"}})) {
			return
		}
		var open map[string]any
		if err := proto.ReadFrame(conn, &open); err != nil || open["op"] != "job.wait.mux" {
			t.Errorf("expected a mux opener, got %v (%v)", open, err)
			return
		}
		if opens.Add(1) <= 2 {
			proto.WriteFrame(conn, full)
			return
		}
		proto.WriteFrame(conn, okReply(map[string]any{"max_jobs": 2}))
		for {
			var frame map[string]any
			if proto.ReadFrame(conn, &frame) != nil {
				return
			}
			if frame["op"] != "wait" {
				continue
			}
			id := NumInt(frame["id"])
			proto.WriteFrame(conn, okReply(map[string]any{"id": id, "job": jobDoc("SUCCEEDED", map[string]any{
				"job_id": frame["job"], "revision": 11, "terminal": true})}))
		}
	})
	t.Cleanup(stop)
	t.Cleanup(b.CloseWaitMux)
	ctx, cancel := context.WithDeadline(context.Background(), deadline)
	defer cancel()
	reply, err := CallFollowingContext(ctx, b, fixtureWait("job_aaaaaaaaaaaaaaaaaaaaaaaa", 10))
	job, _ := reply["job"].(map[string]any)
	if err != nil || NumInt(job["revision"]) != 11 {
		t.Fatalf("a follow through a full wait mux = %v, %v; want the job's revision 11", reply, err)
	}
	if opens.Load() != 3 {
		t.Fatalf("openers %d; want 3 (two refused as full, then the stream)", opens.Load())
	}
}
