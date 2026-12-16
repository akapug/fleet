package main

// `fleetc identity-revoke` is one-way: a revoked key never comes back (fleetd/seatauth.py revoke). A builder ran it as a
// probe on 11-13 believing a dry-run existed, and it revoked a live seat's identity (task/12079). The verb now refuses a
// bare call and takes --dry-run, which names the identity and key it would end and writes nothing.

import (
	"os"
	"strings"
	"testing"
)

// A bare call refuses before it reaches any transport: the refusal names both flags, and no dial error appears.
func TestIdentityRevokeRefusesWithoutConfirmOrDryRun(t *testing.T) {
	out, stderr, rc := runCLI(t, "", "identity-revoke", "--name", "seat-a", "--sock", "/nonexistent/fleetd.sock")
	if rc != 2 || out != "" {
		t.Fatalf("bare revoke: rc=%d stdout=%q stderr=%q", rc, out, stderr)
	}
	if !strings.Contains(stderr, "--confirm") || !strings.Contains(stderr, "--dry-run") {
		t.Fatalf("bare revoke did not name both flags: %q", stderr)
	}
	if strings.Contains(stderr, "fleetc:") {
		t.Fatalf("bare revoke reached the transport instead of refusing: %q", stderr)
	}
}

// --dry-run sends the preview flag; --confirm sends the real call with no dry_run field, so the server's revoke is unchanged.
func TestIdentityRevokeDryRunAndConfirmSendTheRightRequest(t *testing.T) {
	// Keep the Unix socket below sun_path's limit under Fab's isolated TMPDIR (t.TempDir nests too deep).
	state, err := os.MkdirTemp("", "revoke-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(state) })
	seatKey(t, state)
	sockPath, cap, stop := fakeFleetdAuth(t, state)
	defer stop()

	out, errOut, rc := runCLI(t, "", "identity-revoke", "--name", "seat-a", "--dry-run", "--sock", sockPath)
	if rc != 0 || errOut != "" || out != "{\"echo\":true}\n" {
		t.Fatalf("dry-run: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	_, req := cap.snapshot()
	if req["op"] != "identity.revoke" || req["name"] != "seat-a" || req["dry_run"] != true {
		t.Fatalf("dry-run sent %v, want identity.revoke name=seat-a dry_run=true", req)
	}

	out, errOut, rc = runCLI(t, "", "identity-revoke", "--name", "seat-a", "--confirm", "--sock", sockPath)
	if rc != 0 || errOut != "" || out != "{\"echo\":true}\n" {
		t.Fatalf("confirm: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	_, req = cap.snapshot()
	if req["op"] != "identity.revoke" || req["name"] != "seat-a" {
		t.Fatalf("confirm sent %v, want identity.revoke name=seat-a", req)
	}
	if _, present := req["dry_run"]; present {
		t.Fatalf("confirm sent dry_run: %v", req)
	}
}

// The two flags are exclusive: a call that asks to preview and to act is a usage error, never a silent winner.
func TestIdentityRevokeRefusesDryRunWithConfirm(t *testing.T) {
	out, stderr, rc := runCLI(t, "", "identity-revoke", "--name", "seat-a", "--dry-run", "--confirm",
		"--sock", "/nonexistent/fleetd.sock")
	if rc != 2 || out != "" || !strings.Contains(stderr, "exclusive") {
		t.Fatalf("dry-run with confirm: rc=%d stdout=%q stderr=%q", rc, out, stderr)
	}
}
