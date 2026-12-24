package fabd

import (
	"os"
	"testing"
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
