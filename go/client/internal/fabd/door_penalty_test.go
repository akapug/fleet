package fabd

import (
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"os/user"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// This binary stands in for the door's forced command: one channel is one connection to the fabd socket it names.
func init() {
	if sock := os.Getenv("FAB_TEST_BRIDGE"); sock != "" {
		conn, err := net.Dial("unix", sock)
		if err != nil {
			os.Exit(75)
		}
		go func() {
			io.Copy(conn, os.Stdin)
			conn.(*net.UnixConn).CloseWrite()
		}()
		io.Copy(os.Stdout, conn)
		os.Exit(0)
	}
}

// startSshd runs a real sshd at addr with its shipped penalties, forcing every login into the fabd at sock.
func startSshd(t *testing.T, dir, addr, port, sock string) (*exec.Cmd, func(word string) int) {
	t.Helper()
	exe, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	conf, log := filepath.Join(dir, "sshd-"+addr), filepath.Join(dir, "log-"+addr)
	if err := os.WriteFile(conf, []byte(fmt.Sprintf(`ListenAddress %s
Port %s
HostKey %s
AuthorizedKeysFile %s
PidFile none
StrictModes no
UsePAM no
PasswordAuthentication no
KbdInteractiveAuthentication no
PermitRootLogin yes
MaxStartups 100:30:200
MaxSessions 64
LogLevel DEBUG1
ForceCommand exec env FAB_TEST_BRIDGE=%s %s
`, addr, port, filepath.Join(dir, "host"), filepath.Join(dir, "id.pub"), sock, exe)), 0o600); err != nil {
		t.Fatal(err)
	}
	if out, err := exec.Command("/usr/sbin/sshd", "-T", "-f", conf).CombinedOutput(); err != nil {
		t.Fatalf("sshd -T: %v: %s", err, out)
	} else if !strings.Contains(string(out), "persourcepenalties crash") {
		t.Skip("this sshd has no PerSourcePenalties")
	} else if !strings.Contains(string(out), "maxstartups 100:30:200") { // a lone number is taken without a word and changes nothing
		t.Fatalf("sshd reads other limits: %s", out)
	}
	cmd := exec.Command("/usr/sbin/sshd", "-D", "-f", conf, "-E", log)
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { cmd.Process.Kill(); cmd.Wait() })
	said := func(word string) int {
		data, _ := os.ReadFile(log)
		return strings.Count(string(data), word)
	}
	for end := time.Now().Add(10 * time.Second); said("Server listening on") == 0; time.Sleep(20 * time.Millisecond) {
		if time.Now().After(end) {
			data, _ := os.ReadFile(log)
			t.Fatalf("no sshd at %s: %s", addr, data)
		}
	}
	return cmd, said
}

// The door's sshd counted 15 of them as an attack and dropped every login from there for 16 s. Thirty calls share
// a connection to one address, it is dropped under them, and all move to the next address at once: the sshd there
// may count no login given up.
func TestThirtyCallsMoveToTheNextAddressWithNoPenalty(t *testing.T) {
	if _, err := os.Stat("/usr/sbin/sshd"); err != nil {
		t.Skip("no sshd here")
	}
	me, err := user.Current()
	if err != nil {
		t.Skip("this uid has no account to log in to")
	}
	const calls = 30
	var here sync.WaitGroup
	var asked atomic.Int32
	here.Add(calls)
	release := make(chan struct{})
	fabd := fakeFabd(t, func(map[string]any) (map[string]any, []byte) {
		if n := asked.Add(1); n > 1 && n <= calls+1 { // the first call only makes the shared connection
			here.Done()
			<-release
		}
		return map[string]any{"ok": true}, nil
	})
	probe, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	_, port, _ := net.SplitHostPort(probe.Addr().String())
	probe.Close()
	d := newFakeDoor(t, map[string]any{"hosts": []string{"127.0.0.1", "127.0.0.2"}, "ssh_connect_timeout_s": 20})
	os.Unsetenv("FABC_FAKE_SSH")
	was := ending.Swap(false) // an earlier test may have ended this process's sharing
	t.Cleanup(func() { ending.Store(was) })
	if sshPath, err = exec.LookPath("ssh"); err != nil {
		t.Skip("no ssh here")
	}
	door := d.binding.Gateway
	door.User, door.Port = me.Username, port
	dir := filepath.Dir(door.Identity)
	os.Remove(door.Identity + ".pub")
	for _, key := range []string{door.Identity, filepath.Join(dir, "host")} {
		if out, err := exec.Command("ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", key).CombinedOutput(); err != nil {
			t.Fatalf("ssh-keygen: %v: %s", err, out)
		}
	}
	pub, err := os.ReadFile(filepath.Join(dir, "host.pub"))
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(door.KnownHosts, append([]byte(door.Alias+" "), pub...), 0o600); err != nil {
		t.Fatal(err)
	}
	first, _ := startSshd(t, dir, "127.0.0.1", port, fabd.Socket)
	_, said := startSshd(t, dir, "127.0.0.2", port, fabd.Socket)
	t.Cleanup(func() {
		for _, host := range door.Hosts {
			exec.Command(sshPath, "-F", "none", "-o", "ControlPath="+controlPath(atHost(door, host)), "-O", "exit", "--", "x").Run()
		}
	})
	ask := func() error {
		_, err := Call(d.binding, proto.Request{Op: "job.get"}, "", 0)
		return err
	}
	if err := ask(); err != nil {
		t.Fatalf("the first call: %v", err)
	}
	if !masterStands(controlPath(atHost(door, "127.0.0.1"))) {
		t.Fatal("no shared connection stands at the first address")
	}
	var lost atomic.Int32
	failed := make(chan error, calls)
	for range calls {
		go func() {
			err := ask()
			var un *Unreachable
			if errors.As(err, &un) { // cut after its request: the caller asks again
				lost.Add(1)
				err = ask()
			}
			failed <- err
		}()
	}
	here.Wait()
	first.Process.Kill()
	if out, err := exec.Command(sshPath, "-F", "none", "-o", "ControlPath="+controlPath(atHost(door, "127.0.0.1")), "-O", "exit", "--", "x").CombinedOutput(); err != nil {
		t.Fatalf("dropping the shared connection: %v: %s", err, out)
	}
	time.AfterFunc(time.Second, func() { close(release) })
	for range calls {
		if err := <-failed; err != nil {
			t.Errorf("a call that moved: %v", err)
		}
	}
	if t.Failed() {
		data, _ := os.ReadFile(filepath.Join(dir, "log-127.0.0.2"))
		t.Logf("the next address's sshd: %s", data)
	}
	if lost.Load() == 0 {
		t.Fatal("no call was cut, so none moved")
	}
	const penalty = " penalty of "
	if n, moved := said(penalty), said("Accepted publickey"); n != 0 || moved == 0 {
		t.Fatalf("%d calls were cut; the next address took %d logins and logged %d penalties, want some and none", lost.Load(), moved, n)
	}
	// The log this reads does name a penalty: one bare connection makes one.
	bare, err := net.Dial("tcp", "127.0.0.2:"+port)
	if err != nil {
		t.Fatal(err)
	}
	bare.Close()
	for end := time.Now().Add(10 * time.Second); said(penalty) == 0; time.Sleep(50 * time.Millisecond) {
		if time.Now().After(end) {
			t.Fatal("a bare connection logged no penalty: this test reads nothing")
		}
	}
	t.Logf("%d of %d calls were cut and moved; no penalty", lost.Load(), calls)
}
