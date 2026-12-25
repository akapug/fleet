package main


import (
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

// workTable routes `fab work claim` to the front, as routes.json does: a write, not a read, so it is never retried.
func workTable() map[string]any {
	table := testTable("new")
	table["routes"] = map[string]string{"fab work": "new", "fab work claim": "new", "fab work list": "new"}
	table["domains"] = map[string]any{"work": map[string]any{
		"prefix": "fab work", "writer": "new",
		"reads":      []string{"fab work list"},
		"written_by": []string{"fab work claim", "fab work release", "fab work stash", "fab work gc"},
	}}
	return table
}

// claimSilentFront answers the hello and then holds the connection open without answering: the shape a client's read
// deadline meets when the resident is alive and its handler is still running (the claim's room is being cut). It never
// closes what it accepted, because a closed connection reads as a drop (EOF) rather than as a wait that ended.
func claimSilentFront(t *testing.T, root string) (sockPath string, accepted func() int, stop func()) {
	t.Helper()
	if err := os.MkdirAll(filepath.Join(root, "run"), 0o700); err != nil {
		t.Fatal(err)
	}
	sockPath = filepath.Join(root, "run", "fleetd.sock")
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	count := make(chan int, 64)
	done := make(chan struct{})
	go func() {
		defer close(done)
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			count <- 1
			go func(c net.Conn) {
				defer c.Close()
				var hello map[string]any
				if proto.ReadFrame(c, &hello) != nil {
					return
				}
				if proto.WriteFrame(c, map[string]any{
					"ok": true, "proto": proto.Version, "server": "silent/0.1",
					"min_proto": 1, "max_proto": 1,
					"domain_id": "silent-domain", "challenge": "silent-challenge"}) != nil {
					return
				}
				// The claim arrives and the handler is still cutting its room: the connection stays open and
				// says nothing, so the client's read runs to its own deadline.
				// The claim arrives and the handler is still cutting its room: the connection stays open and
				// says nothing, so the client's read runs to its own deadline.
				var req map[string]any
				if proto.ReadFrame(c, &req) != nil {
					return
				}
				select {}
			}(conn)
		}
	}()
	return sockPath, func() int {
			n := 0
			for len(count) > 0 {
				n += <-count
			}
			return n
		}, func() {
			ln.Close()
			<-done
			os.Remove(sockPath)
		}
}

func TestAClaimWhoseWaitEndsSaysItMayHaveGoneThroughAndNamesTheReadBack(t *testing.T) {
	client := buildClient(t)
	home, err := os.MkdirTemp("/tmp", "cw")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(home) })
	// The wait is 200 ms, not the route's 120 s: serveWorkVerb floors a lease verb at workLeaseTimeout (120 s), so
	// pass --timeout 200 (takeWorkTimeout) rather than waiting two minutes. This is that wait's whole cost, and it is the same
	// arm the cure serves.
	table := workTable()
	table["services"] = map[string]any{"fleet": map[string]any{
		"product": "fleet", "socket": "fleetd-front/run/fleetd.sock", "timeout_ms": 200,
	}}
	_, entry := plantPair(t, client, table)
	fab := filepath.Join(filepath.Dir(entry), "fab")
	_, accepted, stop := claimSilentFront(t, filepath.Join(home, "_global", "fleetd-front"))
	defer stop()
	key := []string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}

	// `fab work claim` is a write the table classifies, so the client makes ONE attempt: it never retries a claim,
	// which is what would take two rooms of one lane.
	before := accepted()
	_, stderr, code := runEntry(t, home, fab, key, "work", "claim", "--timeout", "200", "slow-lane")
	if code != 2 {
		t.Fatalf("a claim whose wait ended must exit 2, got %d: %q", code, stderr)
	}
	if n := accepted() - before; n != 1 {
		t.Errorf("a claim made %d connections, want 1 (never retried): %q", n, stderr)
	}
	if !strings.Contains(stderr, "i/o timeout") {
		t.Errorf("the wait's own cause must still be quoted: %q", stderr)
	}
	if !strings.Contains(stderr, "may have gone through") {
		t.Errorf("a claim whose wait ended must say it may have gone through: %q", stderr)
	}
	// The read-back is the READ of the verb's own domain, never the verb that wrote: repeating `fab work claim`
	// would take a second room of the same lane, which is the act the refusal exists to prevent.
	if !strings.Contains(stderr, "run `fab work list` to read the state back") {
		t.Errorf("the refusal must name the one command that tells: %q", stderr)
	}
	if strings.Contains(stderr, "run `fleet fab work claim`") || strings.Contains(stderr, "run `fab work claim`") {
		t.Errorf("the refusal must never name the write it is telling the caller not to repeat: %q", stderr)
	}
}

// TestTheDropOfAWriteAlsoNamesTheCommandThatTells: a dropped connection is the same unknown as a wait that ended, so
// it names the read-back too (the old wording only said "check the seat's state").
func TestTheDropOfAWriteAlsoNamesTheCommandThatTells(t *testing.T) {
	client := buildClient(t)
	_, entry := plantPair(t, client, dropTable())
	fleet := filepath.Join(filepath.Dir(entry), "fleet")
	home, err := os.MkdirTemp("/tmp", "cd")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(home) })
	_, _, stop := droppingFront(t, filepath.Join(home, "_global", "fleetd-front"))
	defer stop()
	key := []string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}

	_, stderr, code := runEntry(t, home, fleet, key, "seat", "down", "some-seat")
	if code != 2 {
		t.Fatalf("a dropped write must exit 2, got %d: %q", code, stderr)
	}
	if !strings.Contains(stderr, "run `fleet seat list` to read the state back") {
		t.Errorf("a dropped write must name the command that tells whether it ran: %q", stderr)
	}
	if strings.Contains(stderr, "run `fleet seat down`") {
		t.Errorf("a dropped write must never name the write it is telling the caller not to repeat: %q", stderr)
	}
}
