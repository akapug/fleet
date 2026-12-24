package fabclient

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
)

const (
	maxPubKeyBytes    = 64 << 10
	maxSSHStderrBytes = 64 << 10
	maxSSHStderrHead  = 8 << 10
)

// ending is set once this process is ending on a signal (EndShared): every
// later dial then rides a connection of its own, so no master it starts
// persists past the process.
var ending atomic.Bool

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
	data, err := readRegularBounded(identity+".pub", maxPubKeyBytes)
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

func validateDoor(door *Door, path string) error {
	if door == nil {
		return fmt.Errorf("nil gateway door")
	}
	for _, c := range []struct {
		label, val, bad string
		nonEmpty        bool
	}{
		{"user", door.User, " \t\r\n\x00@", true},
		{"host", door.Host, " \t\r\n\x00@", true},
		{"port", door.Port, " \t\r\n\x00", true},
		{"alias", door.Alias, " \t\r\n\x00=", false},
		{"ipqos", door.IPQoS, "\r\n\x00=", false},
	} {
		if (c.nonEmpty && c.val == "") || strings.HasPrefix(c.val, "-") || strings.ContainsAny(c.val, c.bad) {
			return fmt.Errorf("invalid gateway %s %q", c.label, c.val)
		}
	}
	for _, p := range []string{door.Identity, door.KnownHosts, path} {
		if strings.ContainsAny(p, "\r\n\x00") {
			return fmt.Errorf("invalid gateway path")
		}
	}
	return nil
}

// sshArgv is client.py's ssh_argv verbatim: no user config and no agent —
// the key and the pinned host key in the client root, nothing else. One
// master per key: a channel on another key's master would be that key's
// identity. path is controlPath(door): "" shares nothing.
func sshArgv(door *Door, path string) []string {
	argv := []string{
		"-F", "none", "-T", "-p", door.Port,
		"-o", "BatchMode=yes", "-o", "IdentitiesOnly=yes", "-o", "IdentityAgent=none",
		"-o", "IdentityFile=" + door.Identity, "-o", "UserKnownHostsFile=" + door.KnownHosts,
		"-o", "GlobalKnownHostsFile=/dev/null", "-o", "StrictHostKeyChecking=yes",
		"-o", "HostKeyAlias=" + door.Alias, "-o", fmt.Sprintf("ConnectTimeout=%d", max(door.SSHConnectTimeoutS, 0)),
		"-o", "LogLevel=ERROR",
		// OpenSSH 10 marks interactive traffic DSCP EF; a wifi hop that drops EF stalls the banner.
		"-o", "IPQoS=" + firstNonEmpty(door.IPQoS, defaultIPQoS),
	}
	// A master whose peer stopped answering ends itself, and every channel on it, within interval x count seconds.
	if alive := doorSetting(door, "server_alive_s"); alive > 0 {
		argv = append(argv, "-o", fmt.Sprintf("ServerAliveInterval=%d", alive),
			"-o", fmt.Sprintf("ServerAliveCountMax=%d", max(doorSetting(door, "server_alive_count"), 0)))
	}
	if path != "" {
		argv = append(argv, "-o", "ControlMaster=auto", "-o", "ControlPath="+path,
			"-o", fmt.Sprintf("ControlPersist=%d", max(door.SSHPersistS, 0)))
	} else {
		argv = append(argv, "-o", "ControlMaster=no", "-o", "ControlPath=none")
	}
	return append(argv, "--", fmt.Sprintf("%s@%s", door.User, door.Host))
}

// controlPath is transport.py's control_path: the shared master's socket for
// this door, or "" when nothing is shared (ssh_persist_s 0, a door marked
// NoMux, an unreadable key, no private control directory). The key names it
// first; then the door and the route's source address, so a route that moves
// (wire to wifi) gets a master of its own, never the old route's. The name is
// transport.py's byte for byte, so both clients share one master per route.
func controlPath(door *Door) string {
	if door == nil || door.SSHPersistS <= 0 || door.NoMux || ending.Load() {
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
	// Calls that name a master of their own share one among themselves, apart from everyone else's.
	if own := os.Getenv("FAB_DOOR_MASTER"); own != "" {
		where += "|" + own
	}
	sum := sha256.Sum256([]byte(where))
	p := fmt.Sprintf("%s/%s-%s", control, name, hex.EncodeToString(sum[:])[:16])
	if len(p) > 107 {
		return ""
	}
	return p
}

// masterUnit is the command that runs an ssh in a scope of its own, or nil where no user systemd answers. A var so
// a test names its own.
var masterUnit = func() []string {
	run, err := exec.LookPath("systemd-run")
	if err != nil {
		return nil
	}
	if _, err := os.Stat(os.Getenv("XDG_RUNTIME_DIR") + "/bus"); err != nil {
		return nil
	}
	return []string{run, "--user", "--scope", "--quiet", "--collect", "--slice=" + masterSlice, "--"}
}

// masterSlice holds those scopes: the tier the tools' own work runs in, with its CPU class and memory line. With no slice
// named systemd puts a scope beside the desktop's apps, where the tier guard froze each connection and moved it here.
// The slice itself and not one below it: a slice below it ends with its last scope, and a scope asked for meanwhile is refused.
const masterSlice = "agents-tools.slice"

// masterUnitOff is set once a scope was refused in this process: its next masters are made without one.
var masterUnitOff atomic.Bool

// masterStands says whether some process listens at path. ssh takes over the socket a killed master left, so that file
// alone is no master.
func masterStands(path string) bool {
	st, err := os.Stat(path)
	if err != nil || st.Mode()&os.ModeSocket == 0 {
		return err == nil
	}
	conn, err := net.DialTimeout("unix", path, time.Second)
	if err == nil {
		conn.Close()
	}
	return !errors.Is(err, syscall.ECONNREFUSED) && !errors.Is(err, os.ErrNotExist)
}

// inUnit waits for the unit's command to become ssh (systemd-run --scope execs it in place): not in once it ended before
// that, late once it took longer than limit.
func inUnit(pid int, runner string, limit time.Duration) (in, late bool) {
	comm := filepath.Base(runner)
	comm = "(" + comm[:min(len(comm), 15)] + ") "
	for end := time.Now().Add(limit); ; time.Sleep(5 * time.Millisecond) {
		stat, err := os.ReadFile(fmt.Sprintf("/proc/%d/stat", pid))
		if err != nil {
			return false, false
		}
		_, state, waiting := bytes.Cut(stat, []byte(comm))
		if !waiting {
			return true, false
		}
		if ended := bytes.HasPrefix(state, []byte("Z")); ended || time.Now().After(end) {
			return false, !ended
		}
	}
}

// dropMasterWait bounds the ssh -O stop that retires a master: transport.py drop_master's timeout.
const dropMasterWait = 5 * time.Second

func dropMaster(path string, was ...os.FileInfo) {
	if path == "" || strings.ContainsAny(path, "\r\n\x00") {
		return
	}
	var match os.FileInfo
	if len(was) > 0 {
		match = was[0]
		if st, err := os.Lstat(path); err != nil || !os.SameFile(st, match) {
			return
		}
	}
	cmd := exec.Command(sshPath, "-F", "none", "-o", "ControlPath="+path, "-O", "stop", "--", "fabd-master")
	cmd.Dir = "/"
	if cmd.Start() == nil {
		done := make(chan struct{})
		go func() { cmd.Wait(); close(done) }()
		timer := time.NewTimer(dropMasterWait)
		select {
		case <-done:
			timer.Stop()
		case <-timer.C:
			cmd.Process.Kill()
			<-done
		}
	}
	if st, err := os.Lstat(path); err == nil && st.Mode()&os.ModeSocket != 0 && (match == nil || os.SameFile(st, match)) {
		os.Remove(path)
	}
}

// retireMaster is dropMaster for the master a call was on: a fresh one another caller made at path since is left standing.
func retireMaster(path string, was os.FileInfo) {
	if was == nil {
		return
	}
	dropMaster(path, was)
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
	fail := func(err error) (*gateway, error) {
		return nil, &Unreachable{Msg: fmt.Sprintf("ssh could not run: %v", err)}
	}
	if err := validateDoor(door, path); err != nil {
		return fail(err)
	}
	errf, err := os.CreateTemp("", "fabc-ssh-")
	if err != nil {
		return fail(err)
	}
	ok := false
	defer func() {
		if !ok {
			errf.Close()
			os.Remove(errf.Name())
		}
	}()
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
		return fail(err)
	}
	here := os.NewFile(uintptr(fds[0]), "fabc-here")
	defer here.Close() // net.FileConn dups the fd; the *os.File stays ours to close.
	there := os.NewFile(uintptr(fds[1]), "fabc-there")

	start := func(unit []string) (*exec.Cmd, error) {
		argv := append(append(unit[:len(unit):len(unit)], sshPath), sshArgv(door, path)...)
		cmd := exec.Command(argv[0], argv[1:]...)
		cmd.Dir, cmd.Stdin, cmd.Stdout, cmd.Stderr = "/", there, there, errf
		for _, env := range os.Environ() {
			if !strings.HasPrefix(env, "SSH_AUTH_SOCK=") && !strings.HasPrefix(env, "SSH_ASKPASS=") &&
				!strings.HasPrefix(env, "SSH_ASKPASS_REQUIRE=") && !strings.HasPrefix(env, "DISPLAY=") {
				cmd.Env = append(cmd.Env, env)
			}
		}
		cmd.Env = append(cmd.Env, "SSH_ASKPASS_REQUIRE=never")
		return cmd, cmd.Start()
	}
	var cmd *exec.Cmd
	if limit := doorSetting(door, "master_unit_s"); path != "" && limit > 0 && !masterUnitOff.Load() && !masterStands(path) {
		if unit := masterUnit(); unit != nil { // this call makes the master
			made, err := start(unit)
			in, late := false, false
			if err == nil {
				in, late = inUnit(made.Process.Pid, unit[0], seconds(limit))
			}
			if in {
				cmd = made
			} else {
				if err == nil {
					made.Process.Kill()
					made.Wait()
				}
				errf.Truncate(0) // what the unit's command said is not ssh's
				errf.Seek(0, io.SeekStart)
				if late { // a manager in a reload answers no one for seconds: this call shares nothing, the next one asks again
					path = ""
				} else {
					masterUnitOff.Store(true)
				}
			}
		}
	}
	if cmd == nil {
		cmd, err = start(nil)
	}
	there.Close() // the child holds its dup; the parent's copy is done
	if err != nil {
		return fail(err)
	}
	conn, err := net.FileConn(here)
	if err != nil {
		cmd.Process.Kill()
		cmd.Wait()
		return fail(err)
	}
	ok = true
	g := &gateway{conn: conn, cmd: cmd, errf: errf, done: make(chan struct{}),
		where: fmt.Sprintf("%s@%s:%s", door.User, door.Host, door.Port), shared: path != "", started: time.Now()}
	go func() {
		err := cmd.Wait()
		g.mu.Lock()
		g.exitErr, g.exited = err, true
		g.mu.Unlock()
		close(g.done)
	}()
	return g, nil
}

// waitExit reports whether ssh has exited within d, like proc.wait(timeout)
// raising TimeoutExpired. The Wait goroutine started at construction stores
// the result, so this and close() can both ask without a second Wait.
func (g *gateway) waitExit(d time.Duration) bool {
	timer := time.NewTimer(d)
	defer timer.Stop()
	select {
	case <-g.done:
		return true
	case <-timer.C:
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
	said := strings.TrimSpace(readSSHStderrBounded(g.errf.Name()))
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

// doorClosed uses the diagnostic already collected by callFailure before hello.
// Both bridges also return 75 for pump failures, and door_bridge.rs for a stalled
// handshake. Only a missing or refused socket proves there was no listener.
func (g *gateway) doorClosed(msg string) bool {
	if g == nil {
		return false
	}
	switch g.exitCode() {
	case 75:
		_, reason, ok := strings.Cut(msg, "fabd is not answering: ")
		return ok && (strings.Contains(reason, "Connection refused") || strings.Contains(reason, "No such file or directory"))
	case 255:
		return strings.HasSuffix(msg, "Connection refused")
	}
	return false
}

func (g *gateway) silentEnd() string {
	rc := g.exitCode()
	after := fmt.Sprintf("%ds", int64(time.Since(g.started).Round(time.Second)/time.Second))
	if rc == 255 {
		over, held := "its own connection", ""
		if g.shared {
			over, held = "a shared connection", ", the process holding it here was stopped"
		}
		return fmt.Sprintf("ssh to the fabd door %s ended (rc 255) %s into the call on %s and said nothing: the door dropped "+
			"the connection (a restart of fabd there closes every channel)%s or the route stopped answering ssh's keepalive; "+
			"run it again, and if it repeats read the door fabd's log", g.where, after, over, held)
	}
	return fmt.Sprintf("the fabd door %s ended the channel (ssh rc %d) %s into the call before fabd answered, and said nothing",
		g.where, rc, after)
}

func readSSHStderrBounded(path string) string {
	f, err := os.Open(path)
	if err != nil {
		return ""
	}
	defer f.Close()
	st, err := f.Stat()
	if err != nil || !st.Mode().IsRegular() {
		return ""
	}
	if st.Size() <= maxSSHStderrBytes {
		data, err := io.ReadAll(io.LimitReader(f, maxSSHStderrBytes))
		if err != nil {
			return ""
		}
		return string(data)
	}
	head := make([]byte, maxSSHStderrHead)
	n, _ := io.ReadFull(f, head)
	tailLen := int64(maxSSHStderrBytes - maxSSHStderrHead)
	if _, err := f.Seek(st.Size()-tailLen, io.SeekStart); err != nil {
		return string(head[:n])
	}
	tail, err := io.ReadAll(io.LimitReader(f, tailLen))
	if err != nil {
		return string(head[:n])
	}
	return string(head[:n]) + "\n" + string(tail)
}

func tailRunes(s string, n int) string {
	if n <= 0 {
		return ""
	}
	if r := []rune(s); len(r) > n {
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
