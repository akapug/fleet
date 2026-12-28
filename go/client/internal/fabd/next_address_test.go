package fabd

import (
	"context"
	"net"
	"os"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// Choosing connects to nothing now: an address a shared connection stands to is taken before one that needs a
// login.
func TestTheNextAddressIsTheOneAMasterStandsTo(t *testing.T) {
	d := newFakeDoor(t, nil)
	was := ending.Swap(false) // an earlier test may have ended this process's sharing
	t.Cleanup(func() { ending.Store(was) })
	door := *d.binding.Gateway
	door.Hosts, door.DoorRememberS = []string{"one.example", "two.example", "three.example"}, 60
	t.Cleanup(func() { forgetHost(&door) })
	if host, err := pickHost(&door, nil); err != nil || host != "one.example" {
		t.Fatalf("with no master: %q, %v, want the first in order", host, err)
	}
	if err := os.WriteFile(controlPath(atHost(&door, "three.example")), nil, 0o600); err != nil {
		t.Fatal(err)
	}
	for _, failed := range [][]lostHost{nil, {{host: "one.example"}}} {
		if host, err := pickHost(&door, failed); err != nil || host != "three.example" {
			t.Fatalf("lost %v: %q, %v, want the one a master stands to", failed, host, err)
		}
	}
	if host, err := pickHost(&door, []lostHost{{host: "three.example"}}); err != nil || host != "one.example" {
		t.Fatalf("its master lost: %q, %v, want the first in order", host, err)
	}
}

// Calls that lose one address together must not forget the one a call has already moved to.
func TestALostAddressForgetsOnlyItself(t *testing.T) {
	d := newFakeDoor(t, nil)
	door := *d.binding.Gateway
	door.Hosts, door.DoorRememberS = []string{"one.example", "two.example"}, 60
	t.Cleanup(func() { forgetHost(&door) })
	b := *d.binding
	b.Gateway = &door
	_, err := callHosts(&b, func(one *Binding) (int, error) {
		if one.Gateway.Host != "one.example" {
			t.Fatalf("dialed %s first", one.Gateway.Host)
		}
		holdHost(&door, "two.example") // another call moved meanwhile
		return 0, &Unreachable{Msg: "cut after its request"}
	})
	if err == nil || heldHost(&door) != "two.example" {
		t.Fatalf("err %v, remembered %q, want two.example", err, heldHost(&door))
	}
	if _, err := callHosts(&b, func(one *Binding) (int, error) { return 0, &Unreachable{Msg: "cut " + one.Gateway.Host} }); err == nil || heldHost(&door) != "" {
		t.Fatalf("err %v, remembered %q, want none once it is lost itself", err, heldHost(&door))
	}
}

// A wait-mux stream that drops from an old address must not forget the address another call has moved to.
func TestWaitMuxLossForgetsOnlyItsOwnAddress(t *testing.T) {
	t.Cleanup(SetReconnectDraw(func(time.Duration) time.Duration { return time.Millisecond }))
	d := newFakeDoor(t, map[string]any{"hosts": []string{"one.example", "two.example"}})
	was := ending.Swap(false)
	t.Cleanup(func() { ending.Store(was) })
	door := d.binding.Gateway
	t.Cleanup(func() { forgetHost(door) })
	var bridges atomic.Int32
	heldAtReconnect := make(chan string, 1)
	t.Cleanup(serveFollowerPeer(t, time.Now().Add(8*time.Second), &bridges, func(conn net.Conn, done <-chan struct{}) {
		n := bridges.Load()
		if n == 2 {
			select {
			case heldAtReconnect <- heldHost(door):
			default:
			}
		}
		if !openFollowerFixture(t, conn) {
			return
		}
		var doc map[string]any
		if proto.ReadFrame(conn, &doc) != nil {
			return
		}
		if n == 1 {
			holdHost(door, "two.example") // another caller moved to two.example while this stream rode one.example
			return                        // cut the stream on one.example
		}
		proto.WriteFrame(conn, okReply(map[string]any{"id": doc["id"], "job": map[string]any{"revision": 2}}))
	}))
	b := *d.binding
	if err := b.EnableWaitMux("proj"); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(b.CloseWaitMux)
	if _, err := CallFollowingContext(context.Background(), &b, fixtureWait("job_aaaaaaaaaaaaaaaaaaaaaaaa", 1)); err != nil {
		t.Fatalf("follow across stream loss: %v", err)
	}
	if got := <-heldAtReconnect; got != "two.example" {
		t.Fatalf("remembered at reconnect = %q, want two.example (stream loss on one.example wiped it)", got)
	}
}
