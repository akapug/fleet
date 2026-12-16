package fabclient

import (
	"errors"
	"os"
	"path/filepath"
	"syscall"
	"testing"
	"time"
)

// TestProveRejectsFIFOWithoutBlocking verifies prove() opens the private key
// non-blocking so a FIFO at the identity path is rejected as UNAUTHENTICATED
// immediately rather than hanging forever before ssh-keygen's timeout starts.
func TestProveRejectsFIFOWithoutBlocking(t *testing.T) {
	t.Parallel()
	dir := t.TempDir()
	fifo := filepath.Join(dir, "id_fifo")
	if err := syscall.Mkfifo(fifo, 0o600); err != nil {
		t.Fatalf("mkfifo: %v", err)
	}
	if err := os.WriteFile(fifo+".pub", []byte("ssh-ed25519 AAAAexample synthetic@example.invalid\n"), 0o600); err != nil {
		t.Fatalf("write pub: %v", err)
	}
	ack := map[string]any{"domain_id": "synthetic-domain", "challenge": "synthetic-challenge"}
	done := make(chan error, 1)
	go func() {
		_, err := prove(fifo, ack, 250*time.Millisecond)
		done <- err
	}()
	select {
	case err := <-done:
		var refused *Refused
		if !errors.As(err, &refused) || refused.Code != "UNAUTHENTICATED" {
			t.Fatalf("prove on FIFO returned %v, want UNAUTHENTICATED Refused", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("prove blocked on FIFO identity instead of failing closed with O_NONBLOCK")
	}
}
