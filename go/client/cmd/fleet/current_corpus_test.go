package main

import (
	"reflect"
	"testing"
)

func TestCorpusBackupExecsTheReleasesFleetdTick(t *testing.T) {
	if routeHandlers["fleet corpus backup"] == nil {
		t.Fatal("fleet corpus backup has no handler")
	}
	got := corpusTickArgv("/rel", "fleet corpus backup", []string{"--dry", "--state-root", "/g"})
	want := []string{"/rel/bin/fleetd", "tick", "corpus", "fleet corpus backup", "--dry", "--state-root", "/g"}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("argv %q, want %q", got, want)
	}
}
