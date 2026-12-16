package fabd

import (
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"net"
	"os"
	"os/exec"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
)

// ending is set once this process is ending on a signal (EndShared): every
// later dial then rides a connection of its own, so no master it starts
// persists past the process.
var ending atomic.Bool

// EndShared is called by a client a signal is ending: its remaining calls (a
// cancel, the log it prints) share no master. The signal that ended this client
// usually ended the shared master too (a unit stop signals its whole cgroup),
// so a dial with ControlMaster=auto would start a fresh one that persists
// ControlPersist seconds past the client. 12-02 17:51 PT: the trunk keeper's
// stop waited 71 s in final-sigterm on such a master.
func EndShared() {
	ending.Store(true)
}

// sshPath names the ssh binary; a var so tests can point it at a stub.
var sshPath = "ssh"

// controlBase holds controlDir's fabc-UID directory: /tmp, so a socket path
// stays under its 107 bytes; a var so a test keeps its masters in scratch.
var controlBase = "/tmp"

// controlDir is client.py's _control_dir: where ssh ControlMasters live. A
// socket path holds 107 bytes, so never under a long TMPDIR — /tmp/fabc-UID.
func controlDir() string {
	path := fmt.Sprintf("%s/fabc-%d", controlBase, os.Getuid())
	if err := os.MkdirAll(path, 0o700); err != nil {
		return ""
	}
	st, err := os.Lstat(path)
	if err != nil || !st.IsDir() || st.Mode().Perm()&0o077 != 0 {
		return ""
	}
	stat, ok := st.Sys().(*syscall.Stat_t)
	if !ok || stat.Uid != uint32(os.Getuid()) {
		return ""
	}
	return path
}

// masterName is client.py's _master_name: the key's own bytes name its
// master — a path does not name a key, since a relative client root is
// another key in another directory. "" when unreadable: then no sharing.
func masterName(identity string) string {
	data, err := os.ReadFile(identity + ".pub")
	if err != nil {
		return ""
	}
	fields := strings.Fields(string(data))
	if len(fields) < 2 {
		return ""
	}
	sum := sha256.Sum256([]byte(fields[1]))
	return hex.EncodeToString(sum[:])[:16]
}

// routeSource is transport.py's _route_source: the local address this host's
// route to the door leaves from, or "" — a UDP connect picks the route and
// sends nothing. A var so a test can move the route. 11-11 2:45pm PT: docking
// the hub moved the route to the door from wifi to the wire, and clients hung
// on masters made on the old route.
var routeSource = func(host, port string) string {
	conn, err := net.Dial("udp", net.JoinHostPort(host, port))
	if err != nil {
		return ""
	}
	defer conn.Close()
	addr, ok := conn.LocalAddr().(*net.UDPAddr)
	if !ok {
		return ""
	}
	if addr.Zone != "" { // getsockname names a link-local address's interface too
		return addr.IP.String() + "%" + addr.Zone
	}
	return addr.IP.String()
}

// sshArgv is client.py's ssh_argv verbatim: no user config and no agent —
// the key and the pinned host key in the client root, nothing else. One
// master per key: a channel on another key's master would be that key's
// identity. path is controlPath(door): "" shares nothing.
func sshArgv(door *Door, path string) []string {
	argv := []string{
		"-F", "none", "-T", "-p", door.Port,
		"-o", "BatchMode=yes",
		"-o", "IdentitiesOnly=yes",
		"-o", "IdentityAgent=none",
		"-o", "IdentityFile=" + door.Identity,
		"-o", "UserKnownHostsFile=" + door.KnownHosts,
		"-o", "GlobalKnownHostsFile=/dev/null",
		"-o", "StrictHostKeyChecking=yes",
		"-o", "HostKeyAlias=" + door.Alias,
		"-o", fmt.Sprintf("ConnectTimeout=%d", door.SSHConnectTimeoutS),
		"-o", "LogLevel=ERROR",
		// OpenSSH 10 marks interactive traffic DSCP EF; a wifi hop that drops EF stalls the banner (11-11 hub undocked).
		"-o", "IPQoS=" + firstNonEmpty(door.IPQoS, defaultIPQoS),
	}
	// A master whose peer stopped answering ends itself, and every channel on it, within interval x count seconds.
	if alive := doorSetting(door, "server_alive_s"); alive != 0 {
		argv = append(argv,
			"-o", fmt.Sprintf("ServerAliveInterval=%d", alive),
			"-o", fmt.Sprintf("ServerAliveCountMax=%d", doorSetting(door, "server_alive_count")))
	}
	if path != "" {
		argv = append(argv,
			"-o", "ControlMaster=auto",
			"-o", "ControlPath="+path,
			"-o", fmt.Sprintf("ControlPersist=%d", door.SSHPersistS))
	} else {
		argv = append(argv,
			"-o", "ControlMaster=no",
			"-o", "ControlPath=none")
	}
	return append(argv, fmt.Sprintf("%s@%s", door.User, door.Host))
}

// controlPath is transport.py's control_path: the shared master's socket for
// this door, or "" when nothing is shared (ssh_persist_s 0, a door marked
// NoMux, an unreadable key, no private control directory). The key names it
// first; then the door and the route's source address, so a route that moves
// (wire to wifi) gets a master of its own, never the old route's. The name is
// transport.py's byte for byte, so both clients share one master per route.
func controlPath(door *Door) string {
	if door.SSHPersistS == 0 || door.NoMux || ending.Load() {
		return ""
	}
	control := controlDir()
	if control == "" {
		return ""
	}
	name := masterName(door.Identity)
	if name == "" {
		return ""
	}
	where := fmt.Sprintf("%s|%s|%s|%s", door.User, door.Host, door.Port, routeSource(door.Host, door.Port))
	sum := sha256.Sum256([]byte(where))
	return fmt.Sprintf("%s/%s-%s", control, name, hex.EncodeToString(sum[:])[:16])
}

// dropMasterWait bounds the ssh -O exit that ends a silent master: transport.py drop_master's timeout.
const dropMasterWait = 5 * time.Second

// dropMaster is transport.py's drop_master: end the master at path (ssh -O
// exit on its own socket), and take the socket away if it would not go.
func dropMaster(path string) {
	cmd := exec.Command(sshPath, "-F", "none", "-o", "ControlPath="+path, "-O", "exit", "fabd-master")
	cmd.Dir = "/"
	if cmd.Start() == nil {
		done := make(chan struct{})
		go func() { cmd.Wait(); close(done) }()
		select {
		case <-done:
		case <-time.After(dropMasterWait):
			cmd.Process.Kill()
			<-done
		}
	}
	os.Remove(path)
}

// gateway is client.py's _Gateway: one ssh channel as a socket. fabd sees
// one connection and the frames are the same.
type gateway struct {
	conn net.Conn
	cmd  *exec.Cmd
	errf *os.File // ssh's stderr, a real file: the master ssh forks keeps it

	where   string    // user@host:port, the door this channel dials
	shared  bool      // a channel on a shared master, whose own errors land in the stderr of the call that made it
	started time.Time // when ssh started, so a silent end says how far into the call it came

	mu      sync.Mutex
	exited  bool
	exitErr error
	done    chan struct{}
}

// newGateway builds the channel: socketpair, ssh with the child's end as
// both stdin and stdout (the same *os.File, exactly as Popen's
// stdin=there/stdout=there), stderr to a temp file.
func newGateway(door *Door, path string) (*gateway, error) {
	argv := sshArgv(door, path)
	errf, err := os.CreateTemp("", "fabc-ssh-")
	if err != nil {
		return nil, &Unreachable{Msg: fmt.Sprintf("ssh could not run: %v", err)}
	}
	// Socketpair has no portable CLOEXEC flag. Hold the fork lock until both
	// descriptors are marked so concurrent commands cannot inherit the channel.
	syscall.ForkLock.RLock()
	fds, err := syscall.Socketpair(syscall.AF_UNIX, syscall.SOCK_STREAM, 0)
	if err == nil {
		syscall.CloseOnExec(fds[0])
		syscall.CloseOnExec(fds[1])
	}
	syscall.ForkLock.RUnlock()
	if err != nil {
		errf.Close()
		os.Remove(errf.Name())
		return nil, &Unreachable{Msg: fmt.Sprintf("ssh could not run: %v", err)}
	}
	here := os.NewFile(uintptr(fds[0]), "fabc-here")
	there := os.NewFile(uintptr(fds[1]), "fabc-there")

	cmd := exec.Command(sshPath, argv...)
	cmd.Dir = "/"
	cmd.Stdin = there
	cmd.Stdout = there
	cmd.Stderr = errf
	if err := cmd.Start(); err != nil {
		here.Close()
		there.Close()
		errf.Close()
		os.Remove(errf.Name())
		return nil, &Unreachable{Msg: fmt.Sprintf("ssh could not run: %v", err)}
	}
	there.Close() // the child holds its dup; the parent's copy is done

	conn, err := net.FileConn(here)
	if err != nil {
		here.Close()
		cmd.Process.Kill()
		cmd.Wait()
		errf.Close()
		os.Remove(errf.Name())
		return nil, &Unreachable{Msg: fmt.Sprintf("ssh could not run: %v", err)}
	}
	// net.FileConn dups the fd; the *os.File stays ours to close.
	here.Close()

	g := &gateway{conn: conn, cmd: cmd, errf: errf, done: make(chan struct{}),
		where: fmt.Sprintf("%s@%s:%s", door.User, door.Host, door.Port), shared: path != "", started: time.Now()}
	go func() {
		err := cmd.Wait()
		g.mu.Lock()
		g.exitErr = err
		g.exited = true
		g.mu.Unlock()
		close(g.done)
	}()
	return g, nil
}

// waitExit reports whether ssh has exited within d, like proc.wait(timeout)
// raising TimeoutExpired. The Wait goroutine started at construction stores
// the result, so this and close() can both ask without a second Wait.
func (g *gateway) waitExit(d time.Duration) bool {
	select {
	case <-g.done:
		return true
	case <-time.After(d):
		return false
	}
}

func (g *gateway) exitCode() int {
	g.mu.Lock()
	defer g.mu.Unlock()
	if !g.exited {
		return -1
	}
	if g.exitErr == nil {
		return 0
	}
	if ee, ok := g.exitErr.(*exec.ExitError); ok {
		return ee.ExitCode()
	}
	return -1
}

// why is _Gateway.why: after the channel died, a refusal if ssh said one,
// else the stderr tail — "" while ssh still runs (TimeoutExpired -> None).
func (g *gateway) why() (string, *Refused) {
	if !g.waitExit(2 * time.Second) {
		return "", nil
	}
	// cmd.Wait() already reaped ssh, so its stderr file is complete.
	data, _ := os.ReadFile(g.errf.Name())
	said := strings.TrimSpace(string(data))
	if g.exitCode() == 255 {
		for _, pair := range []struct{ word, code string }{
			{"Permission denied", "UNAUTHENTICATED"},
			{"Host key verification failed", "HOST_KEY"},
			{"REMOTE HOST IDENTIFICATION", "HOST_KEY"},
		} {
			if strings.Contains(said, pair.word) {
				return "", &Refused{Code: pair.code, Detail: tailRunes(said, 200)}
			}
		}
	}
	tail := tailRunes(said, 200)
	if tail == "" {
		tail = g.silentEnd()
	}
	return tail, nil
}

// silentEnd names a channel that ended with nothing on ssh's stderr: which layer ended it and what that means. ssh says
// nothing when it exits 255 as a channel on a shared master whose connection dropped (the master's own "closed by remote
// host" goes to the stderr of the call that made it), and nothing at LogLevel=ERROR when its keepalive gives up. Any other
// rc is the door's gateway command ending the channel without fabd's answer. 11-14: `fab gc NODE` said only "gateway
// channel closed (rc 255)" when a restart of the door's fabd dropped every channel mid-call (task/12200).
func (g *gateway) silentEnd() string {
	rc := g.exitCode()
	after := fmt.Sprintf("%ds", int64(time.Since(g.started).Round(time.Second)/time.Second))
	if rc == 255 {
		over := "its own connection"
		if g.shared {
			over = "a shared connection"
		}
		return fmt.Sprintf("ssh to the fabd door %s ended (rc 255) %s into the call on %s and said nothing: the door dropped "+
			"the connection (a restart of fabd there closes every channel) or the route stopped answering ssh's keepalive; "+
			"run it again, and if it repeats read the door fabd's log", g.where, after, over)
	}
	return fmt.Sprintf("the fabd door %s ended the channel (ssh rc %d) %s into the call before fabd answered, and said nothing",
		g.where, rc, after)
}

func tailRunes(s string, n int) string {
	r := []rune(s)
	if len(r) > n {
		return string(r[len(r)-n:])
	}
	return s
}

// close is _Gateway.close: our end of the socketpair first (ssh sees EOF on
// its stdin), then up to 2 s for it to exit, then kill.
func (g *gateway) close() {
	g.conn.Close()
	if !g.waitExit(2 * time.Second) {
		g.cmd.Process.Kill()
	}
	<-g.done
	g.errf.Close()
	os.Remove(g.errf.Name())
}
