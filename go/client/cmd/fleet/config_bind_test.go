package main

import "testing"

// "fab config" refused "no fabd bound" from a registered project's checkout, where "fab whoami" bound: the front binds it to
// the caller's project, and a caller that names its own client root or already has one is left alone.
func TestAnUnboundConfigCallIsBoundToItsProject(t *testing.T) {
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FABD_SOCKET", "")
	for _, args := range [][]string{{"config"}, {"config", "get"}, {"config", "set", "ci.target_slot_max_gb", "60", "--until", "2h"}} {
		if !bindHop(t.TempDir(), "fab config", args) {
			t.Errorf("%v is not bound to its project", args)
		}
	}
	if bindHop(t.TempDir(), "fab config", []string{"config", "get", "--client-root", "/r"}) {
		t.Error("a call that names its client root is bound over it")
	}
	t.Setenv("FABD_CLIENT_ROOT", "/bound")
	if bindHop(t.TempDir(), "fab config", []string{"config", "get"}) {
		t.Error("a bound call is bound again")
	}
}
