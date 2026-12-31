package main

import (
	"os"
	"path/filepath"
	"testing"
)

func TestHookCapMatchesTheSharedAnswer(t *testing.T) {
	read := func(name string) []byte {
		data, err := os.ReadFile(filepath.Join("testdata", name))
		if err != nil {
			t.Fatal(err)
		}
		return data
	}
	got := capHookPayload(filepath.Join(t.TempDir(), "run", "fleetd.sock"), read("hookcap_input.json"))
	if want := read("hookcap_cut.json"); string(got) != string(want) {
		t.Fatalf("the cap moved: %d bytes, the shared answer %d\n%.300s\n%.300s", len(got), len(want), got, want)
	}
}
