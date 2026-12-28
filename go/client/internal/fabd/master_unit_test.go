package fabd

import (
	"context"
	"io"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// pingDoor is a fake door whose fabd answers every call.
func pingDoor(t *testing.T, tuned map[string]any) *fakeDoor {
	door := newFakeDoor(t, tuned)
	var bridges atomic.Int32
	t.Cleanup(serveFollowerPeer(t, time.Now().Add(20*time.Second), &bridges, func(conn net.Conn, done <-chan struct{}) {
		if !followerHello(t, conn, okReply(nil)) {
			return
		}
		var request map[string]any
		if proto.ReadFrame(conn, &request) == nil {
			proto.WriteFrame(conn, okReply(nil))
		}
	}))
	was := ending.Swap(false) // an earlier test may have ended this process's sharing
	masterUnitOff.Store(false)
	t.Cleanup(func() { masterUnitOff.Store(false); ending.Store(was) })
	return door
}

// unitRunner stands in for systemd-run: it notes its run, then does what then says.
func unitRunner(t *testing.T, then string) (ran func() int) {
	dir := t.TempDir()
	run, log := filepath.Join(dir, "own-unit"), filepath.Join(dir, "log")
	if err := os.WriteFile(run, []byte("#!/bin/sh\necho run >> "+log+"\nshift\n"+then+"\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	masterUnit = func() []string { return []string{run, "--"} }
	return func() int {
		data, _ := os.ReadFile(log) // fail-open-allow: no file is no run
		return strings.Count(string(data), "run")
	}
}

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

// The shared master had been made by a short unit (an edit check's), and that unit's end killed it and every
// channel on it.
func TestASharedMasterIsMadeInAUnitOfItsOwn(t *testing.T) {
	door := pingDoor(t, nil)
	ran := unitRunner(t, `exec "$@"`)
	for range 2 {
		if _, err := Call(door.binding, proto.Request{Op: "ping"}, "", 5*time.Second); err != nil {
			t.Fatal(err)
		}
	}
	if got := ran(); got != 1 {
		t.Fatalf("the call that makes the master runs ssh in a unit, one on a standing master does not: %d runs", got)
	}
	if dials := door.lines(t, "dial"); len(dials) != 2 {
		t.Fatalf("one ssh a call: %v", dials)
	}
}

// TestAMasterThatDiedLeavingItsSocketIsMadeAnewInAUnit: ssh takes over a socket no one listens on and is the next master,
// so a socket left by a killed one must not count as a standing master: the new one would live in the caller's unit.
func TestAMasterThatDiedLeavingItsSocketIsMadeAnewInAUnit(t *testing.T) {
	door := pingDoor(t, nil)
	ran := unitRunner(t, `exec "$@"`)
	left, err := net.ListenUnix("unix", &net.UnixAddr{Name: controlPath(door.binding.Gateway), Net: "unix"})
	if err != nil {
		t.Fatal(err)
	}
	left.SetUnlinkOnClose(false)
	left.Close()
	if _, err := Call(door.binding, proto.Request{Op: "ping"}, "", 5*time.Second); err != nil || ran() != 1 {
		t.Fatalf("a dead master's socket: %v, %d runs in a unit, want 1", err, ran())
	}
}

// TestAFullMastersCallerLeavesTheNextMasterStanding: many callers on one full master fail together; the first makes a
// fresh one, and the others must not retire that too.
func TestAFullMastersCallerLeavesTheNextMasterStanding(t *testing.T) {
	door := pingDoor(t, nil)
	if _, err := Call(door.binding, proto.Request{Op: "ping"}, "", 5*time.Second); err != nil {
		t.Fatal(err)
	}
	path, refuse := controlPath(door.binding.Gateway), filepath.Join(t.TempDir(), "refuse")
	if err := os.WriteFile(refuse, []byte("1"), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FAKE_SSH_REFUSE_SHARED", refuse)
	first := true
	_, err := onUsableMaster(door.binding, "node.sleep", func(b *Binding) (*callConn, error) {
		c, err := openCall(context.Background(), b, "node.sleep", 5*time.Second)
		if first { // another caller was faster: its fresh master stands at the path by now
			first = false
			if err := os.WriteFile(path+".new", []byte("live"), 0o600); err != nil {
				t.Fatal(err)
			}
			if err := os.Rename(path+".new", path); err != nil {
				t.Fatal(err)
			}
		}
		return c, err
	})
	if err == nil {
		t.Fatal("the full master refused no channel")
	}
	if stops := door.lines(t, "stop"); len(stops) != 0 {
		t.Fatalf("another caller's fresh master was retired: %v", stops)
	}
}

// TestRetireMasterLeavesGoneAndReplacedSocketsAlone: a caller whose old master was already removed must not spawn stop,
// and when another caller replaces the socket while stop runs, dropMaster must not unlink the fresh socket.
func TestRetireMasterLeavesGoneAndReplacedSocketsAlone(t *testing.T) {
	door := pingDoor(t, nil)
	path := controlPath(door.binding.Gateway)
	ln1, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	was, err := os.Lstat(path)
	if err != nil {
		t.Fatal(err)
	}
	ln1.Close() // old master already gone: ENOENT
	retireMaster(path, was)
	if stops := door.lines(t, "stop"); len(stops) != 0 {
		t.Fatalf("retireMaster ran stop on a gone socket: %v", stops)
	}

	// Re-create an old socket, and have ssh -O stop unlink it and replace it with a fresh listener socket before exiting.
	ln2, err := net.ListenUnix("unix", &net.UnixAddr{Name: path, Net: "unix"})
	if err != nil {
		t.Fatal(err)
	}
	ln2.SetUnlinkOnClose(false)
	defer ln2.Close()
	was2, err := os.Lstat(path)
	if err != nil {
		t.Fatal(err)
	}
	dir := t.TempDir()
	swap := filepath.Join(dir, "swap-ssh")
	script := "#!/bin/sh\nrm -f " + path + "\npython3 -c 'import socket,sys; s=socket.socket(socket.AF_UNIX); s.bind(sys.argv[1]); s.listen(1)' " + path + "\n"
	if err := os.WriteFile(swap, []byte(script), 0o700); err != nil {
		t.Fatal(err)
	}
	savedSSH := sshPath
	sshPath = swap
	t.Cleanup(func() { sshPath = savedSSH })
	retireMaster(path, was2)
	st, err := os.Lstat(path)
	if err != nil {
		t.Fatalf("fresh socket created during stop was unlinked: %v", err)
	}
	if os.SameFile(st, was2) {
		t.Fatal("test setup failed: socket was not replaced")
	}
	os.Remove(path)
}

// TestACallGoesWithoutAUnitItCannotHave: a systemd that refuses the scope costs a process one try; one that does not
// answer in time costs the call client.ssh_master_unit_s.
func TestACallGoesWithoutAUnitItCannotHave(t *testing.T) {
	for name, then := range map[string]string{
		"refused": "echo 'Failed to start transient scope unit: Connection timed out' >&2; exit 1",
		"late":    "kill -STOP $$",
	} {
		t.Run(name, func(t *testing.T) {
			door := pingDoor(t, map[string]any{"master_unit_s": 1})
			ran := unitRunner(t, then)
			for range 2 {
				if _, err := Call(door.binding, proto.Request{Op: "ping"}, "", 5*time.Second); err != nil {
					t.Fatalf("the call goes without a unit: %v", err)
				}
				// A manager in a reload is late and well again seconds later: that call shares nothing, for a master made in
				// the caller's unit would cut the others at its end.
				if _, err := os.Stat(controlPath(door.binding.Gateway)); (err == nil) != (name == "refused") {
					t.Fatalf("a shared master stands: %v", err == nil)
				}
				dropMaster(controlPath(door.binding.Gateway))
			}
			if got, want := ran(), map[string]int{"refused": 1, "late": 2}[name]; got != want {
				t.Fatalf("a refused unit is not asked for again, a late one is: %d runs, want %d", got, want)
			}
			if dials := door.lines(t, "dial"); len(dials) != 2 {
				t.Fatalf("one ssh a call: %v", dials)
			}
		})
	}
	t.Run("off", func(t *testing.T) {
		door := pingDoor(t, map[string]any{"master_unit_s": 0})
		ran := unitRunner(t, `exec "$@"`)
		if _, err := Call(door.binding, proto.Request{Op: "ping"}, "", 5*time.Second); err != nil || ran() != 0 {
			t.Fatalf("0 turns it off: %v, %d runs", err, ran())
		}
	})
}

// TestAFollowSaysFabdAnswersWhenItDoes: a job.wait holds its answer up to wait.max_ms, and the line that ends an outage
// used to wait for it, so a 5 s cut read as 35.
func TestAFollowSaysFabdAnswersWhenItDoes(t *testing.T) {
	t.Cleanup(SetReconnectDraw(func(time.Duration) time.Duration { return time.Millisecond }))
	out, err := os.CreateTemp(t.TempDir(), "err")
	if err != nil {
		t.Fatal(err)
	}
	saved := os.Stderr
	os.Stderr = out
	defer func() { os.Stderr = saved }()
	said := func() int {
		data, err := io.ReadAll(io.NewSectionReader(out, 0, 1<<20))
		if err != nil {
			t.Fatal(err)
		}
		return strings.Count(string(data), "fabd answers again")
	}
	calls := 0
	// Through the wait's own stream: cut once, then held open with the answer still to come.
	b := newFakeDoor(t, nil).binding
	if err := b.EnableWaitMux("proj"); err != nil {
		t.Fatal(err)
	}
	var bridges, sessions atomic.Int32
	t.Cleanup(serveFollowerPeer(t, time.Now().Add(8*time.Second), &bridges, func(conn net.Conn, done <-chan struct{}) {
		if sessions.Add(1) == 1 || !openFollowerFixture(t, conn) {
			return
		}
		var doc map[string]any
		if err := proto.ReadFrame(conn, &doc); err != nil {
			t.Errorf("the member wait: %v", err)
			return
		}
		if got := said(); got != 1 {
			t.Errorf("fabd holds the wait and the line has come %d times", got)
		}
		proto.WriteFrame(conn, okReply(map[string]any{"id": doc["id"], "job": map[string]any{"revision": 11}}))
	}))
	t.Cleanup(b.CloseWaitMux)
	if _, err := CallFollowing(b, fixtureWait("job_aaaaaaaaaaaaaaaaaaaaaaaa", 10)); err != nil {
		t.Fatal(err)
	}
	if err := out.Truncate(0); err != nil {
		t.Fatal(err)
	}
	if _, err := out.Seek(0, io.SeekStart); err != nil {
		t.Fatal(err)
	}
	// And through a channel that cannot say so before its answer.
	_, err = followAnswered(context.Background(), newFakeDoor(t, nil).binding, false, fixtureWait("job_a", 1), func(context.Context, func()) (map[string]any, error) {
		calls++
		if calls == 1 {
			return nil, unreachable("job.wait", io.EOF)
		}
		return okReply(nil), nil
	})
	if err != nil || said() != 1 {
		t.Fatalf("%v, said %d times", err, said())
	}
}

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
