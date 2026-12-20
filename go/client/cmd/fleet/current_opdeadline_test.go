package main


import (
	"os"
	"path/filepath"
	"testing"
	"time"
)

// opDeadlineSock gives a socket path whose state root is dir (fleetd's <state_root>/run/fleetd.sock layout).
func opDeadlineSock(t *testing.T, dir string) string {
	t.Helper()
	sockPath := filepath.Join(dir, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o755); err != nil {
		t.Fatal(err)
	}
	return sockPath
}

func TestOpTimeoutMsExplicitAlwaysWins(t *testing.T) {
	sockPath := opDeadlineSock(t, t.TempDir())
	for _, op := range []string{"chat.read", "chat.post", "work.peek", "no.such.op"} {
		if got := opTimeoutMs(sockPath, op, 1234); got != 1234 {
			t.Errorf("opTimeoutMs(%q, 1234) = %d, want the explicit 1234", op, got)
		}
	}
	// 0 is an explicit bound too (the no-deadline the owner verbs' special cases carry).
	if got := opTimeoutMs(sockPath, "owner.run", 0); got != 0 {
		t.Errorf("opTimeoutMs(owner.run, 0) = %d, want 0", got)
	}
}

func TestOpTimeoutMsAutoIsTheCatalog(t *testing.T) {
	sockPath := opDeadlineSock(t, t.TempDir())
	for op, want := range map[string]int{
		"chat.read":    2000,
		"chat.post":    30000,
		"chat.pending": 30000,
		"chat.meld":    30000,
		"settings.set": 30000,
		"land.admit":   30000,
		"work.peek":    120000,
		"owner.run":    30000,
	} {
		if got := opTimeoutMs(sockPath, op, -1); got != want {
			t.Errorf("opTimeoutMs(%q, -1) = %d, want %d", op, got, want)
		}
	}
}

func TestOpTimeoutMsReadsTheSettingsFiles(t *testing.T) {
	dir := t.TempDir()
	sockPath := opDeadlineSock(t, dir)
	if err := os.WriteFile(filepath.Join(dir, "settings.json"),
		[]byte(`{"client.op_deadline_ms":{"chat.post":45000},"fleetd.handler_timeout_s":45}`), 0o600); err != nil {
		t.Fatal(err)
	}
	// The override answers, and the write op's floor is the raised handler deadline (45 s).
	if got := opTimeoutMs(sockPath, "chat.post", -1); got != 45000 {
		t.Errorf("chat.post = %d, want 45000", got)
	}
	if got := opTimeoutMs(sockPath, "chat.pending", -1); got != 45000 {
		t.Errorf("chat.pending = %d, want the handler floor 45000", got)
	}
}

func TestChatTransportCallTimeout(t *testing.T) {
	sockPath := opDeadlineSock(t, t.TempDir())
	// Untimed: the op's setting, never under the 2000 ms the scan carries.
	plain := chatTransport{sock: sockPath, timeoutMs: 2000}
	if got := plain.callTimeout(sockPath, "chat.post"); got != 30*time.Second {
		t.Errorf("chat.post untimed = %v, want 30s", got)
	}
	if got := plain.callTimeout(sockPath, "chat.read"); got != 2*time.Second {
		t.Errorf("chat.read untimed = %v, want 2s", got)
	}
	// A verb's own floor rides above the catalog (the break-glass ack's 150 s).
	wide := chatTransport{sock: sockPath, timeoutMs: breakGlassAckMs}
	if got := wide.callTimeout(sockPath, "chat.ack"); got != 150*time.Second {
		t.Errorf("chat.ack untimed with the ack floor = %v, want 150s", got)
	}
	// An explicit --timeout always wins, floor or not.
	timed := chatTransport{sock: sockPath, timeoutMs: 500, timed: true}
	if got := timed.callTimeout(sockPath, "chat.post"); got != 500*time.Millisecond {
		t.Errorf("chat.post timed = %v, want 500ms", got)
	}
}
