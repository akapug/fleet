package fabd

import (
	"fmt"
	"net"
	"os"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

// A follow waits on the machine's carrier (go/fabclient/waitcarrier.go) and starts no ssh of its own; the first one that
// finds none starts it, once.
func TestAFollowWaitsOnTheCarrier(t *testing.T) {
	d := newFakeDoor(t, map[string]any{"wait_carrier_s": 30})
	savedExe, savedRun, savedEnding := carrierExe, runCarrier, ending.Swap(false) // an earlier test may have ended this process's sharing
	t.Cleanup(func() { carrierExe, runCarrier = savedExe, savedRun; ending.Store(savedEnding) })
	carrierExe = func() string { return "/release/bin/fabclient" }
	var starts int
	runCarrier = func(path, exe string, spec carrierSpec) {
		starts++
		if spec.Project != "proj" || spec.Door == nil || spec.Door.Host != "door.example" || exe != "/release/bin/fabclient" {
			t.Errorf("the carrier was started with %+v by %s", spec, exe)
		}
		listener, err := net.Listen("unix", path)
		if err != nil {
			t.Error(err)
			return
		}
		t.Cleanup(func() { listener.Close() })
		go func() {
			for {
				conn, err := listener.Accept()
				if err != nil {
					return
				}
				go serveFakeCarrier(conn)
			}
		}()
	}
	before, _ := os.ReadFile(d.log)
	var follows sync.WaitGroup
	for n := range 8 {
		follows.Add(1)
		go func() {
			defer follows.Done()
			b, job := *d.binding, fmt.Sprintf("job_%024x", n)
			if final, err := Follow(&b, "proj", job, true); err != nil || final["job_id"] != job || final["state"] != "SUCCEEDED" {
				t.Errorf("follow of %s ended %v (%v)", job, final, err)
			}
		}()
	}
	follows.Wait()
	if after, _ := os.ReadFile(d.log); string(after) != string(before) || starts != 1 {
		t.Fatalf("8 follows started %d carriers and this ssh: %s", starts, after[len(before):])
	}
}

func serveFakeCarrier(conn net.Conn) {
	defer conn.Close()
	var hello, open map[string]any
	if proto.ReadFrame(conn, &hello) != nil ||
		proto.WriteFrame(conn, okReply(map[string]any{"features": []string{WaitMuxFeature, WaitMuxFollowFeature}})) != nil ||
		proto.ReadFrame(conn, &open) != nil || proto.WriteFrame(conn, okReply(map[string]any{"max_jobs": 8})) != nil {
		return
	}
	for {
		var wait map[string]any
		if proto.ReadFrame(conn, &wait) != nil {
			return
		}
		proto.WriteFrame(conn, okReply(map[string]any{"id": wait["id"], "job": map[string]any{"job_id": wait["job"],
			"state": "SUCCEEDED", "node": "n1", "revision": 2, "terminal": true, "exit_code": 0}}))
	}
}

// Both clients name a carrier alike, or each would run its own beside the other's: the same words stand in the other
// client's test.
func TestBothClientsNameACarrierAlike(t *testing.T) {
	b := newFakeDoor(t, map[string]any{"wait_carrier_s": 30}).binding
	b.Gateway.Hosts = []string{"a.example", "b.example"}
	got := carrierPath(&Binding{Project: "proj", Gateway: b.Gateway}, "/release/bin/fabclient")
	if want := fmt.Sprintf("%s/wait-81a7632ab0f1c5c1-04b6509c41023dce", controlDir()); got != want {
		t.Fatalf("carrier path %s, want %s", got, want)
	}
}
