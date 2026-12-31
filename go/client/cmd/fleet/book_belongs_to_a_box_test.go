package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestBookBelongsToABoxNotAProject(t *testing.T) {
	release := t.TempDir()
	record := filepath.Join(t.TempDir(), "argv")
	if err := os.MkdirAll(filepath.Join(release, "bin"), 0o755); err != nil {
		t.Fatal(err)
	}
	stub := "#!/bin/sh\n{ echo BOXBOOK; echo \"FABD_CLIENT_ROOT=$FABD_CLIENT_ROOT\"; echo \"FABD_PROJECT=$FABD_PROJECT\"; " +
		"for a in \"$@\"; do echo \"$a\"; done; } >" + record + "\n"
	if err := os.WriteFile(filepath.Join(release, "bin", "fabc-client"), []byte(stub), 0o755); err != nil {
		t.Fatal(err)
	}
	home := t.TempDir()
	box := filepath.Join(home, "_global", "fabd-client")
	if err := os.MkdirAll(box, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(box, "fabd-client.json"), []byte("{}"), 0o644); err != nil {
		t.Fatal(err)
	}
	// The box root's fabd settings catalog: boxRoot reads fabd.box_client_root through it (empty default).
	if err := os.MkdirAll(filepath.Join(release, "fleetd"), 0o755); err != nil {
		t.Fatal(err)
	}
	catalog := `{"keys":{"fabd.box_client_root":{"type":"text","default":"","empty_ok":true}}}`
	if err := os.WriteFile(filepath.Join(release, "fleetd", "fab-defaults.json"), []byte(catalog), 0o644); err != nil {
		t.Fatal(err)
	}
	env := []string{"FAB_HOME=" + home, "FLEET_HOME=" + home, "HOME=" + home,
		"FABD_CLIENT_ROOT=", "FABD_SOCKET=", "FABD_TOKEN_FILE=", "FABD_PROJECT=", "FABD_REPO="}
	line := []string{"book", "host-a", "end", "--id", "b1796800000-12ab34"}
	out, code := serveChild(t, release, env, line...)
	got, err := os.ReadFile(record)
	if err != nil {
		t.Fatalf("fab %v: nothing ran (exit %d): %s", line, code, out)
	}
	want := "BOXBOOK\nFABD_CLIENT_ROOT=" + box + "\nFABD_PROJECT=\n" + strings.Join(line, "\n") + "\n"
	if string(got) != want || code != 0 {
		t.Fatalf("fab %v: ran %q (exit %d, %s), want %q", line, got, code, out, want)
	}
}
