package main

import (
	"reflect"
	"testing"

	clientsock "github.com/akapug/fleet/client/internal/sock"
)

func TestPauseTransportAnywhereKeepsGrammar(t *testing.T) {
	for _, args := range [][]string{
		{"--sock", "/fixture.sock", "list", "--json", "--key-file", "/fixture.key", "--timeout=30000"},
		{"list", "--json", "--sock=/fixture.sock", "--key-file=/fixture.key", "--timeout", "30000"},
	} {
		if err := validatePauseTransport(args); err != nil {
			t.Fatal(err)
		}
		sock, timeout, key, tail := clientsock.SplitClientFlags(args)
		if *sock != "/fixture.sock" || *timeout != 30000 || *key != "/fixture.key" || !reflect.DeepEqual(tail, []string{"list", "--json"}) {
			t.Fatalf("transport lost grammar: %q %d %q %q", *sock, *timeout, *key, tail)
		}
	}
}

func TestPauseTransportInvalidNeverSilentlyUsesDefault(t *testing.T) {
	for _, args := range [][]string{
		{"list", "--sock"}, {"list", "--key-file", "--json"},
		{"list", "--timeout=bad"}, {"list", "--timeout", "0"},
		{"list", "--timeout=-1"}, {"list", "--key-file="},
	} {
		if validatePauseTransport(args) == nil {
			t.Fatalf("accepted invalid transport %q", args)
		}
	}
}
