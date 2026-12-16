package main

import (
	"os"
	"strings"
	"testing"
)

func TestRecordsAttestForwardsOnlyCursorAndCallerProof(t *testing.T) {
	state, err := os.MkdirTemp("", "ra") // short: a unix socket path holds 108 bytes, and t.TempDir's run long under Fab's TMPDIR
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(state) })
	seatKey(t, state)
	path, captured, stop := fakeFleetdAuth(t, state)
	defer stop()
	out, stderr, rc := runCLI(t, "", "records-attest", "--sock", path,
		"--after", "0", "--through", "15", "--limit", "3")
	if rc != 0 || stderr != "" || out != "{\"echo\":true}\n" {
		t.Fatalf("attest: rc=%d stdout=%q stderr=%q", rc, out, stderr)
	}
	_, req := captured.snapshot()
	if len(req) != 5 || req["op"] != "records.attest" || req["auth"] == nil ||
		req["after"] != float64(0) || req["through"] != float64(15) || req["limit"] != float64(3) {
		t.Fatalf("attest request: %v", req)
	}
	if _, _, rc = runCLI(t, "", "records-attest", "--sock", path); rc != 0 {
		t.Fatalf("default cursor exited %d", rc)
	}
	_, req = captured.snapshot()
	if len(req) != 2 || req["op"] != "records.attest" || req["auth"] == nil {
		t.Fatalf("omitted flags became fields: %v", req)
	}
	for _, field := range []string{"--record", "--purpose", "--namespace", "--endpoint"} {
		out, stderr, rc = runCLI(t, "", "records-attest", field, "forged")
		if rc != 2 || out != "" || !strings.Contains(stderr, "flag provided but not defined") {
			t.Fatalf("%s: rc=%d stdout=%q stderr=%q", field, rc, out, stderr)
		}
	}
}
