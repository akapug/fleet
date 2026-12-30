package sock


import (
	"os"
	"path/filepath"
	"testing"
)

// deadlineSock gives a socket path whose state root (its grandparent) is dir, where the settings files land.
func deadlineSock(t *testing.T, dir string) string {
	t.Helper()
	sockPath := filepath.Join(dir, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o755); err != nil {
		t.Fatal(err)
	}
	return sockPath
}

func writeSettings(t *testing.T, dir, name, body string) {
	t.Helper()
	if err := os.WriteFile(filepath.Join(dir, name), []byte(body), 0o600); err != nil {
		t.Fatal(err)
	}
}

func TestOpDeadlineMsDefaults(t *testing.T) {
	sockPath := deadlineSock(t, t.TempDir())
	for op, want := range map[string]int{
		"chat.read":      OpDeadlineReadDefaultMs,
		"ping":           OpDeadlineReadDefaultMs,
		"chat.post":      OpDeadlineWriteMs,
		"chat.pending":   OpDeadlineWriteMs,
		"settings.set":   OpDeadlineWriteMs,
		"land.admit":     OpDeadlineWriteMs,
		"work.peek":      OpDeadlineWorkMs,
		"work.release":   OpDeadlineWorkMs,
		"chat.delivered": OpDeadlineReadDefaultMs,
	} {
		if got := OpDeadlineMs(sockPath, op); got != want {
			t.Errorf("OpDeadlineMs(%q) = %d, want %d", op, got, want)
		}
	}
	// An op the catalog never names takes the "*" rest.
	if got := OpDeadlineMs(sockPath, "no.such.op"); got != OpDeadlineReadDefaultMs {
		t.Errorf("OpDeadlineMs(no.such.op) = %d, want %d", got, OpDeadlineReadDefaultMs)
	}
}

func TestOpDeadlineMsOverridesEnvelopeWins(t *testing.T) {
	dir := t.TempDir()
	sockPath := deadlineSock(t, dir)
	writeSettings(t, dir, "settings.json", `{"fleetd.handler_deadlines_s":{"chat.post":45}}`)
	writeSettings(t, dir, "settings-overrides.json",
		`{"version":3,"values":{"fleetd.handler_deadlines_s":{"chat.post":60}}}`)
	if got := OpDeadlineMs(sockPath, "chat.post"); got != 60000 {
		t.Errorf("chat.post = %d, want the overrides envelope's 60000", got)
	}
}

func TestOpDeadlineMsHandlerDeadlinesPerOp(t *testing.T) {
	dir := t.TempDir()
	sockPath := deadlineSock(t, dir)
	writeSettings(t, dir, "settings.json",
		`{"fleetd.handler_deadlines_s":{"chat.post":90}}`)
	if got := OpDeadlineMs(sockPath, "chat.post"); got != 90000 {
		t.Errorf("chat.post = %d, want its handler_deadlines_s entry 90000", got)
	}
	if got := OpDeadlineMs(sockPath, "chat.pending"); got != OpDeadlineWriteMs {
		t.Errorf("chat.pending = %d, want the compiled write default %d", got, OpDeadlineWriteMs)
	}
	// A read op is never floored: the handler deadline bounds writes, not reads.
	if got := OpDeadlineMs(sockPath, "chat.read"); got != OpDeadlineReadDefaultMs {
		t.Errorf("chat.read = %d, want the read default", got)
	}
}

func TestOpDeadlineMsNoSocketNoSettings(t *testing.T) {
	// No socket path resolves no state root: the compiled defaults answer.
	if got := OpDeadlineMs("", "chat.post"); got != OpDeadlineWriteMs {
		t.Errorf("OpDeadlineMs(\"\", chat.post) = %d, want %d", got, OpDeadlineWriteMs)
	}
}
