package fabd

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestASharedMasterOutlivesTheCallThatMadeIt(t *testing.T) {
	d := newFakeDoor(t, map[string]any{"mux_answer_s": 1})
	masterUnitOff.Store(false)
	t.Cleanup(func() { masterUnitOff.Store(false) })
	dir := t.TempDir()
	run, log := filepath.Join(dir, "own-unit"), filepath.Join(dir, "log")
	if err := os.WriteFile(run, []byte("#!/bin/sh\necho run >> "+log+"\nshift\nexec \"$@\"\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	masterUnit = func() []string { return []string{run, "--"} }
	for range 2 {
		if _, err := d.whoami(t, 6*time.Second); err != nil {
			t.Fatal(err)
		}
	}
	if data, err := os.ReadFile(log); err != nil || strings.Count(string(data), "run") != 1 {
		t.Fatalf("the call that makes the master runs ssh in a unit, one on a standing master does not: %q %v", data, err)
	}
	// Another caller's fresh master stands at the path by the time this call gives up on the silent one.
	path := controlPath(d.binding.Gateway)
	was, err := os.Lstat(path)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path+".new", []byte("live "), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(path+".new", path); err != nil {
		t.Fatal(err)
	}
	retireMaster(path, was)
	if stops := d.lines(t, "stop"); len(stops) != 0 {
		t.Fatalf("another caller's fresh master was retired: %v", stops)
	}
}

// With no slice named, a scope landed beside the desktop's apps and the tier guard moved it out again.
func TestTheMastersUnitNamesTheToolsSlice(t *testing.T) {
	dir := t.TempDir()
	for _, name := range []string{"systemd-run", "bus"} {
		if err := os.WriteFile(filepath.Join(dir, name), nil, 0o700); err != nil {
			t.Fatal(err)
		}
	}
	t.Setenv("PATH", dir)
	t.Setenv("XDG_RUNTIME_DIR", dir)
	want := filepath.Join(dir, "systemd-run") + " --user --scope --quiet --collect --slice=agents-tools.slice --"
	if got := strings.Join(masterUnit(), " "); got != want {
		t.Fatalf("the shared connection's unit is started with\n%s, want\n%s", got, want)
	}
}
