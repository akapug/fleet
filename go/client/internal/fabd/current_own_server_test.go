package fabd

import (
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/fabdtest"
	"github.com/akapug/fleet/client/internal/proto"
)

// ownServerCase is a server whose door is closed, with a client root the way init-local leaves one; start reopens it.
func ownServerCase(t *testing.T, marked bool) (*Binding, *atomic.Int32, *atomic.Int32) {
	t.Helper()
	shrinkDrain(t, 300*time.Millisecond)
	var sent, starts atomic.Int32
	s := fabdtest.New(t, func(string, map[string]any) map[string]any {
		sent.Add(1)
		return okReply(map[string]any{"job": "job_mine"})
	})
	reopen := hideSocket(t, s.Socket)
	b := testBinding(t, s)
	root := t.TempDir()
	if err := os.MkdirAll(filepath.Join(root, "run"), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "fabd.json"), []byte("{}"), 0o600); err != nil {
		t.Fatal(err)
	}
	real := s.Socket
	b.Socket = filepath.Join(root, "run", "fabd.sock")
	client := t.TempDir()
	b.Identity = filepath.Join(client, "id_ed25519")
	if marked {
		if err := os.WriteFile(filepath.Join(client, ".init-local.json"), []byte(`{"fabd":"`+root+`"}`), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	old := serveOwn
	ownServerTried.Store(false)
	serveOwn = func(got string) error {
		starts.Add(1)
		if got != root {
			t.Errorf("started %q, want %q", got, root)
		}
		reopen()
		b.Identity = "" // the stand-in server takes the token, not a key proof
		return os.Symlink(real, b.Socket)
	}
	t.Cleanup(func() { serveOwn = old; ownServerTried.Store(false) })
	return b, &sent, &starts
}

func TestCurrentACallStartsTheServerInitLocalSetUp(t *testing.T) {
	b, sent, starts := ownServerCase(t, true)
	reply, err := Call(b, proto.Request{Op: "job.submit"}, "", 0)
	if err != nil || Str(reply["job"]) != "job_mine" || sent.Load() != 1 || starts.Load() != 1 {
		t.Fatalf("a call to our own stopped server = %v, %v, sent %d, started %d; want it started once and sent once", reply, err, sent.Load(), starts.Load())
	}
}

func TestCurrentAServerSomebodyElseRunsIsNeverStarted(t *testing.T) {
	b, sent, starts := ownServerCase(t, false)
	if _, err := Call(b, proto.Request{Op: "job.submit"}, "", 0); err == nil || sent.Load() != 0 || starts.Load() != 0 {
		t.Fatalf("no marker: err %v, sent %d, started %d; want the plain no-answer", err, sent.Load(), starts.Load())
	}
}

func TestCurrentWaitZeroStartsNothing(t *testing.T) {
	b, _, starts := ownServerCase(t, true)
	shrinkDrain(t, 0)
	if _, err := Call(b, proto.Request{Op: "whoami"}, "", 0); err == nil || starts.Load() != 0 {
		t.Fatalf("wait 0: err %v, started %d", err, starts.Load())
	}
}
