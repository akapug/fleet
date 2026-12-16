package fabd

// A shared ssh master never outlives the route it was made on, and a call never hangs on a silent one (transport.py's
// cure, tests/fabd/test_ssh_master.py). No real ssh runs: the test binary stands in for ssh (fakeSSH), keeps its
// "masters" as marker files in a scratch control directory, and relays a live channel to a fabdtest fabd.

import (
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/fabdtest"
	"github.com/akapug/fleet/client/internal/proto"
)

func TestMain(m *testing.M) {
	if os.Getenv("FABC_FAKE_SSH") != "" {
		os.Exit(fakeSSH(os.Args[1:]))
	}
	os.Exit(m.Run())
}

// fakeSSH is ssh as the client drives it. ControlMaster=auto on a path with no master makes one there, on the route in
// FAKE_ROUTE; on a path whose master was made on another route, or marked silent, it is a channel on a master whose peer
// is gone: it accepts the bytes and says nothing, ever. -O exit ends a master. Every run is a line in FAKE_SSH_LOG.
func fakeSSH(args []string) int {
	if os.Getenv("FAKE_SSH_CHECK_FDS") == "1" {
		for fd := 3; fd < 256; fd++ {
			if _, err := syscall.Getsockname(fd); err == nil {
				fmt.Fprintln(os.Stderr, "unexpected inherited socket", fd)
				return 1
			}
		}
		return 0
	}
	opts := map[string]string{}
	port, exit := "", false
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "-o":
			if i+1 < len(args) {
				key, value, _ := strings.Cut(args[i+1], "=")
				opts[key] = value
				i++
			}
		case "-p":
			if i+1 < len(args) {
				port = args[i+1]
				i++
			}
		case "-O":
			exit = i+1 < len(args) && args[i+1] == "exit"
			i++
		case "-F":
			i++
		}
	}
	dest := args[len(args)-1]
	path := opts["ControlPath"]
	if strings.Contains(path, "%C") { // ssh's own hash of the connection: user, host and port, never the route
		sum := sha256.Sum256([]byte(dest + ":" + port))
		path = strings.ReplaceAll(path, "%C", hex.EncodeToString(sum[:8]))
	}
	route := os.Getenv("FAKE_ROUTE")
	wd, _ := os.Getwd()
	if logf, err := os.OpenFile(os.Getenv("FAKE_SSH_LOG"), os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o600); err == nil {
		if exit {
			fmt.Fprintf(logf, "exit cwd=%s %s\n", wd, path)
		} else {
			fmt.Fprintf(logf, "dial pid=%d cwd=%s route=%s path=%s %s\n", os.Getpid(), wd, route, path, strings.Join(args, " "))
		}
		logf.Close()
	}
	if exit {
		os.Remove(path)
		return 0
	}
	if opts["ControlMaster"] == "auto" && path != "" && path != "none" {
		if data, err := os.ReadFile(path); err == nil {
			if string(data) != "live "+route {
				time.Sleep(time.Hour) // the master's peer is gone: nothing ever answers
				return 255
			}
		} else if err := os.WriteFile(path, []byte("live "+route), 0o600); err != nil {
			fmt.Fprintln(os.Stderr, "fake ssh:", err)
			return 255
		}
	}
	conn, err := net.Dial("unix", os.Getenv("FAKE_FABD"))
	if err != nil {
		fmt.Fprintln(os.Stderr, "ssh: connect to host door.example: Connection refused")
		return 255
	}
	go io.Copy(conn, os.Stdin)
	if os.Getenv("FAKE_DROP") != "" {
		// The door's connection drops once fabd said hello: a restart of fabd there, mid-call. ssh as a channel on a
		// shared master then exits 255 and says nothing.
		buf := make([]byte, 1<<16)
		n, _ := conn.Read(buf)
		os.Stdout.Write(buf[:n])
		time.Sleep(300 * time.Millisecond)
		return 255
	}
	io.Copy(os.Stdout, conn)
	if os.Getenv("FAKE_CUT") != "" {
		return 255 // every byte fabd sent arrived, then the connection dropped: an EOF that looks whole
	}
	return 0
}

type fakeDoor struct {
	binding *Binding
	log     string
	control string
}

// newFakeDoor binds a gateway door whose ssh is fakeSSH and whose masters live in a scratch control directory; door
// names extra fields of fabd-client.json's gateway.
func newFakeDoor(t *testing.T, door map[string]any) *fakeDoor {
	t.Helper()
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		return okReply(map[string]any{"echo_op": op})
	})
	// The control directory holds sockets on a real door: a short root, as fabdtest's own.
	base, err := os.MkdirTemp("/tmp", "fabc-ctl-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(base) })
	root := t.TempDir()
	if err := os.WriteFile(filepath.Join(root, "id.pub"), []byte("ssh-ed25519 AAAAfixturekey fixture\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	gw := map[string]any{"host": "door.example", "port": 8724, "user": "u", "identity": "id", "known_hosts": "kh",
		"ssh_persist_s": 30, "ssh_connect_timeout_s": 2}
	for k, v := range door {
		gw[k] = v
	}
	data, _ := json.Marshal(map[string]any{"gateway": gw, "project": "proj"})
	if err := os.WriteFile(filepath.Join(root, "fabd-client.json"), data, 0o600); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{"FABD_SOCKET", "FABD_TOKEN_FILE", "FABD_PROJECT", "FABD_REPO"} {
		t.Setenv(name, "")
	}
	log := filepath.Join(root, "ssh.log")
	t.Setenv("FABC_FAKE_SSH", "1")
	t.Setenv("FAKE_SSH_LOG", log)
	t.Setenv("FAKE_FABD", s.Socket)
	t.Setenv("FAKE_ROUTE", "wifi")
	savedSSH, savedBase, savedRoute := sshPath, controlBase, routeSource
	sshPath, controlBase = os.Args[0], base
	routeSource = func(host, port string) string { return os.Getenv("FAKE_ROUTE") }
	t.Cleanup(func() { sshPath, controlBase, routeSource = savedSSH, savedBase, savedRoute })
	b, err := Bind(root)
	if err != nil {
		t.Fatalf("Bind: %v", err)
	}
	if b.Gateway == nil {
		t.Fatalf("binding has no gateway: %+v", b)
	}
	return &fakeDoor{binding: b, log: log, control: fmt.Sprintf("%s/fabc-%d", base, os.Getuid())}
}

func (d *fakeDoor) lines(t *testing.T, word string) []string {
	t.Helper()
	data, err := os.ReadFile(d.log)
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		t.Fatal(err)
	}
	var out []string
	for _, line := range strings.Split(string(bytes.TrimSpace(data)), "\n") {
		if strings.HasPrefix(line, word+" ") {
			out = append(out, line)
		}
	}
	return out
}

func option(line, name string) string {
	for _, word := range strings.Fields(line) {
		if value, ok := strings.CutPrefix(word, name+"="); ok {
			return value
		}
	}
	return ""
}

func TestControlDirectoryMustBePrivateAndReal(t *testing.T) {
	saved := controlBase
	controlBase = t.TempDir()
	t.Cleanup(func() { controlBase = saved })
	control := fmt.Sprintf("%s/fabc-%d", controlBase, os.Getuid())
	if got := controlDir(); got != control {
		t.Fatalf("private directory refused: %q", got)
	}
	if err := os.Chmod(control, 0o755); err != nil {
		t.Fatal(err)
	}
	if got := controlDir(); got != "" {
		t.Fatalf("shared directory accepted: %q", got)
	}
	if err := os.Remove(control); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(t.TempDir(), control); err != nil {
		t.Fatal(err)
	}
	if got := controlDir(); got != "" {
		t.Fatalf("symlink accepted: %q", got)
	}
}

func TestGatewayDoesNotLeakSocketPairIntoChild(t *testing.T) {
	saved := sshPath
	sshPath = os.Args[0]
	t.Cleanup(func() { sshPath = saved })
	t.Setenv("FABC_FAKE_SSH", "1")
	t.Setenv("FAKE_SSH_CHECK_FDS", "1")
	g, err := newGateway(&Door{User: "fixture", Host: "fixture.invalid", Port: "22"}, "")
	if err != nil {
		t.Fatal(err)
	}
	defer g.close()
	if !g.waitExit(5*time.Second) || g.exitCode() != 0 {
		said, _ := g.why()
		t.Fatalf("descriptor inheritance check failed: %s", said)
	}
}

func (d *fakeDoor) whoami(t *testing.T, timeout time.Duration) (time.Duration, error) {
	t.Helper()
	began := time.Now()
	reply, err := Call(d.binding, proto.Request{Op: "whoami"}, "", timeout)
	if err == nil && reply["echo_op"] != "whoami" {
		t.Fatalf("reply = %v", reply)
	}
	return time.Since(began), err
}

// shippedClient is a client.* setting as fabd/defaults.json ships it: the one table both clients read.
func shippedClient(t *testing.T, key string) int64 {
	t.Helper()
	data, err := os.ReadFile(filepath.Join("..", "..", "..", "fabd", "defaults.json"))
	if err != nil {
		t.Fatal(err)
	}
	var doc struct {
		Service map[string]any `json:"service"`
	}
	if err := json.Unmarshal(data, &doc); err != nil {
		t.Fatal(err)
	}
	value, ok := doc.Service[key].(float64)
	if !ok {
		t.Fatalf("fabd/defaults.json service has no %s", key)
	}
	return int64(value)
}

// The silent peer: a master that stands on the live route but whose peer stopped answering. A call through it gets no
// hello within mux_answer_s, ends that master, and answers on a connection of its own, well inside the call's timeout.
func TestASilentSharedMasterIsDroppedAndTheCallRedials(t *testing.T) {
	d := newFakeDoor(t, map[string]any{"mux_answer_s": 1})
	if _, err := d.whoami(t, 6*time.Second); err != nil {
		t.Fatalf("first call: %v", err)
	}
	masters, _ := filepath.Glob(filepath.Join(d.control, "*"))
	if len(masters) != 1 {
		t.Fatalf("masters after the first call = %v", masters)
	}
	if err := os.WriteFile(masters[0], []byte("silent"), 0o600); err != nil {
		t.Fatal(err)
	}
	took, err := d.whoami(t, 6*time.Second)
	if err != nil {
		t.Fatalf("a call on a silent master: %v (after %s)", err, took)
	}
	if took > 4*time.Second {
		t.Fatalf("a call on a silent master took %s; mux_answer_s is 1", took)
	}
	exits := d.lines(t, "exit")
	if len(exits) != 1 || !strings.HasSuffix(exits[0], masters[0]) {
		t.Fatalf("exits = %v, want one on %s", exits, masters[0])
	}
	dials := d.lines(t, "dial")
	if len(dials) != 3 || option(dials[2], "ControlMaster") != "no" || option(dials[2], "ControlPath") != "none" {
		t.Fatalf("the redial is not a connection of its own: %v", dials)
	}
}

// A client a signal is ending (EndShared) dials on a connection of its own: the signal usually ended the shared master
// too, and a fresh ControlMaster=auto master would persist ControlPersist seconds past the client, holding its unit's stop
// in final-sigterm (12-02 17:51 PT, the trunk keeper's: 71 s).
func TestAnEndingClientStartsNoMaster(t *testing.T) {
	d := newFakeDoor(t, nil)
	if _, err := d.whoami(t, 8*time.Second); err != nil {
		t.Fatalf("first call: %v", err)
	}
	EndShared()
	t.Cleanup(func() { ending.Store(false) })
	if _, err := d.whoami(t, 8*time.Second); err != nil {
		t.Fatalf("a call after the signal: %v", err)
	}
	dials := d.lines(t, "dial")
	if len(dials) != 2 || option(dials[0], "ControlMaster") != "auto" {
		t.Fatalf("dials = %v", dials)
	}
	if option(dials[1], "ControlMaster") != "no" || option(dials[1], "ControlPath") != "none" {
		t.Fatalf("an ending client's dial may start a master: %v", dials[1])
	}
}

// The route change: the master was made on wifi; the hub docks and the route leaves from the wire. The call makes a
// master of its own for the new route at once, never a channel on the old route's master, and drops nothing.
func TestARouteChangeNeverReusesTheOldRoutesMaster(t *testing.T) {
	d := newFakeDoor(t, map[string]any{"mux_answer_s": 5})
	if _, err := d.whoami(t, 8*time.Second); err != nil {
		t.Fatalf("first call: %v", err)
	}
	t.Setenv("FAKE_ROUTE", "wire")
	took, err := d.whoami(t, 8*time.Second)
	if err != nil {
		t.Fatalf("a call after the route moved: %v (after %s)", err, took)
	}
	if took > 2*time.Second {
		t.Fatalf("a call after the route moved took %s", took)
	}
	dials := d.lines(t, "dial")
	if len(dials) != 2 {
		t.Fatalf("dials = %v", dials)
	}
	before, after := option(dials[0], "path"), option(dials[1], "path")
	if before == "" || before == after {
		t.Fatalf("both routes share one master: %s and %s", before, after)
	}
	if exits := d.lines(t, "exit"); len(exits) != 0 {
		t.Fatalf("a route change dropped a master: %v", exits)
	}
	// transport.py's control_path names the same socket, so both clients share one master per route.
	sum := sha256.Sum256([]byte("u|door.example|8724|wire"))
	if want := filepath.Join(d.control, masterName(d.binding.Gateway.Identity)+"-"+hex.EncodeToString(sum[:])[:16]); after != want {
		t.Fatalf("the wire route's master is %s, transport.py names %s", after, want)
	}
}

// Keepalive: a master whose peer goes silent ends itself within interval x count; the door's values win, else the
// shipped client.* settings. The packets go unmarked (IPQoS none), as transport.py's.
func TestTheClientSshKeepsAliveFromTheSettings(t *testing.T) {
	d := newFakeDoor(t, map[string]any{"server_alive_s": 4, "server_alive_count": 2})
	if _, err := d.whoami(t, 6*time.Second); err != nil {
		t.Fatalf("call: %v", err)
	}
	dial := d.lines(t, "dial")[0]
	if option(dial, "ServerAliveInterval") != "4" || option(dial, "ServerAliveCountMax") != "2" || option(dial, "IPQoS") != "none" {
		t.Fatalf("argv = %s", dial)
	}
	if option(dial, "ConnectTimeout") != "2" {
		t.Fatalf("argv = %s", dial)
	}

	shipped := newFakeDoor(t, nil)
	if _, err := shipped.whoami(t, 6*time.Second); err != nil {
		t.Fatalf("call: %v", err)
	}
	dial = shipped.lines(t, "dial")[0]
	if option(dial, "ServerAliveInterval") != fmt.Sprint(shippedClient(t, "client.ssh_server_alive_s")) ||
		option(dial, "ServerAliveCountMax") != fmt.Sprint(shippedClient(t, "client.ssh_server_alive_count")) {
		t.Fatalf("argv = %s", dial)
	}
	if option(dial, "cwd") != "/" {
		t.Fatalf("ssh spawned outside root cwd: %s", dial)
	}
}

// A follow on an admitted job reads through a fabd outage longer than call_retrying's budget, for the patience window.
func TestFollowReadsThroughAFabdOutage(t *testing.T) {
	saved := retryDelays
	retryDelays = []time.Duration{time.Millisecond, time.Millisecond, time.Millisecond, time.Millisecond, time.Millisecond}
	t.Cleanup(func() { retryDelays = saved })
	t.Setenv("FABD_FOLLOW_PATIENCE_S", "30")
	var calls atomic.Int32
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if calls.Add(1) <= 9 {
			return nil // no answer: fabd is down
		}
		return okReply(map[string]any{"job": fabdtest.Job("SUCCEEDED", map[string]any{"revision": 5})})
	})
	job, err := Follow(testBinding(t, s), "proj", "job_1", true)
	if err != nil {
		t.Fatalf("Follow through a short outage: %v", err)
	}
	if Str(job["state"]) != "SUCCEEDED" {
		t.Fatalf("job = %v", job)
	}
}

// Past the patience window the follow ends naming the setting and the read that follows the job again.
func TestFollowPastItsPatienceNamesTheRefollow(t *testing.T) {
	saved := retryDelays
	retryDelays = []time.Duration{10 * time.Millisecond}
	t.Cleanup(func() { retryDelays = saved })
	t.Setenv("FABD_FOLLOW_PATIENCE_S", "1")
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any { return nil })
	_, err := Follow(testBinding(t, s), "proj", "job_1", true)
	var un *Unreachable
	if !errors.As(err, &un) {
		t.Fatalf("err = %v, want Unreachable", err)
	}
	for _, want := range []string{"client.follow_patience_s", "fab job wait job_1"} {
		if !strings.Contains(un.Msg, want) {
			t.Fatalf("%q does not name %q", un.Msg, want)
		}
	}
}

// 11-13: a fabd held 127 of its 128 connections, 106 of them one job's `fab job wait`s. Each was its own client
// process (a seat started a background wait every ~12 s), never one client leaking: this pins that a follow reading
// through no-answer rounds reaps every ssh it ran, so one follow holds at most one connection.
func TestAFollowReapsEverySshItRan(t *testing.T) {
	saved := retryDelays
	retryDelays = []time.Duration{time.Millisecond}
	t.Cleanup(func() { retryDelays = saved })
	t.Setenv("FABD_FOLLOW_PATIENCE_S", "30")
	d := newFakeDoor(t, nil)
	var waits atomic.Int32
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if waits.Add(1) <= 6 {
			return nil // no answer: the channel closes with no reply
		}
		return okReply(map[string]any{"job": fabdtest.Job("SUCCEEDED", map[string]any{"revision": 5})})
	})
	t.Setenv("FAKE_FABD", s.Socket)
	job, err := Follow(d.binding, "proj", "job_1", true)
	if err != nil || Str(job["state"]) != "SUCCEEDED" {
		t.Fatalf("Follow = %v, %v", job, err)
	}
	dials := d.lines(t, "dial")
	if len(dials) != 7 {
		t.Fatalf("dials = %d, want 7 (6 silent rounds, 1 answered): %v", len(dials), dials)
	}
	for _, dial := range dials {
		pid, err := strconv.Atoi(option(dial, "pid"))
		if err != nil {
			t.Fatalf("dial line names no pid: %s", dial)
		}
		if err := syscall.Kill(pid, 0); !errors.Is(err, syscall.ESRCH) {
			t.Fatalf("ssh pid %d outlived its call (kill -0: %v): %s", pid, err, dial)
		}
	}
}

// A follow of an admitted job reads a full fabd (stream.max_connections, refused at the hello before any request
// frame) as no answer within its patience; every other refusal stays an answer.
func TestFollowRidesOutAFullFabd(t *testing.T) {
	saved := retryDelays
	retryDelays = []time.Duration{time.Millisecond}
	t.Cleanup(func() { retryDelays = saved })
	t.Setenv("FABD_FOLLOW_PATIENCE_S", "30")
	full := map[string]any{"ok": false, "error": "BACKPRESSURE", "detail": "stream.max_connections"}
	var hellos atomic.Int32
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		return okReply(map[string]any{"job": fabdtest.Job("SUCCEEDED", map[string]any{"revision": 5})})
	})
	s.RefuseHello(func() map[string]any {
		if hellos.Add(1) <= 3 {
			return full
		}
		return nil
	})
	job, err := Follow(testBinding(t, s), "proj", "job_1", true)
	if err != nil || Str(job["state"]) != "SUCCEEDED" {
		t.Fatalf("Follow through a full fabd = %v, %v", job, err)
	}
	if n := hellos.Load(); n != 4 {
		t.Fatalf("hellos = %d, want 4", n)
	}

	other := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": false, "error": "BACKPRESSURE", "detail": "operation.max_inflight 9"}
	})
	_, err = Follow(testBinding(t, other), "proj", "job_1", true)
	var refused *Refused
	if !errors.As(err, &refused) || refused.Detail != "operation.max_inflight 9" || len(other.Seen()) != 1 {
		t.Fatalf("another refusal was not final: %v (asked %d)", err, len(other.Seen()))
	}

	principalFull := map[string]any{"ok": false, "error": "BACKPRESSURE",
		"detail": "stream.max_connections_per_principal: principal=fixture held=2 limit=2"}
	for _, atHello := range []bool{true, false} {
		t.Run(fmt.Sprintf("principal-full-hello-%t", atHello), func(t *testing.T) {
			var count atomic.Int32
			principal := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
				if !atHello && count.Add(1) <= 2 {
					return principalFull
				}
				return okReply(map[string]any{"job": fabdtest.Job("SUCCEEDED", map[string]any{"revision": 5})})
			})
			if atHello {
				principal.RefuseHello(func() map[string]any {
					if count.Add(1) <= 2 {
						return principalFull
					}
					return nil
				})
			}
			job, err := Follow(testBinding(t, principal), "proj", "job_1", true)
			if err != nil || Str(job["state"]) != "SUCCEEDED" || count.Load() != 3 {
				t.Fatalf("principal-capped Follow = %v, %v (attempts %d)", job, err, count.Load())
			}
		})
	}

	// A submit asks a full fabd again too, client.submit_full_attempts times (submitfull_test.go), then the refusal stands.
	savedSleep := fullSleep
	fullSleep = func(time.Duration) {}
	t.Cleanup(func() { fullSleep = savedSleep })
	busy := fabdtest.New(t, func(op string, fields map[string]any) map[string]any { return okReply(nil) })
	busy.RefuseHello(func() map[string]any { return full })
	_, err = CallRetrying(testBinding(t, busy), proto.Request{Op: "job.submit"}, "fabc-k")
	if want := int(doorSetting(nil, "submit_full_attempts")) + 1; !errors.As(err, &refused) || len(busy.Hellos()) != want {
		t.Fatalf("a submit past its full attempts: %v (hellos %d, want %d)", err, len(busy.Hellos()), want)
	}
}

// 11-14 (task/12200): a restart of the door's fabd dropped `fab gc NODE`'s channel mid-call, and ssh, a channel on a shared
// master, exited 255 with nothing on stderr; the client said only "gateway channel closed (rc 255)". The error names the
// op, the door, how far into the call, the shared connection and what a silent 255 means.
func TestASilentlyDroppedChannelNamesTheDoorAndWhy(t *testing.T) {
	t.Cleanup(SetRetryDelays([]time.Duration{time.Millisecond})) // node.gc is ResendSafe: the drop repeats, and is named
	d := newFakeDoor(t, nil)
	t.Setenv("FAKE_DROP", "1")
	_, err := Call(d.binding, proto.Request{Op: "node.gc", Fields: map[string]any{"node": "node-a"}}, "", 6*time.Second)
	var un *Unreachable
	if !errors.As(err, &un) {
		t.Fatalf("a dropped channel: %v (%T), want *Unreachable", err, err)
	}
	msg := un.Error()
	for _, want := range []string{"node.gc: ", "fabd door u@door.example:8724", "rc 255", "said nothing", "a shared connection",
		"restart of fabd there", "keepalive"} {
		if !strings.Contains(msg, want) {
			t.Errorf("the error %q does not say %q", msg, want)
		}
	}
	if strings.Contains(msg, "gateway channel closed") {
		t.Errorf("the error is still the bare %q", msg)
	}
}

// 11-14 (task/12200): an artifact stream whose channel dropped read to an EOF that looked whole, and the tar reader failed
// later as "unexpected end of data". A sink read to its EOF is whole only when ssh ended clean.
func TestAStreamCutByADroppedChannelIsNamed(t *testing.T) {
	t.Cleanup(SetRetryDelays([]time.Duration{time.Millisecond})) // job.artifacts is ResendSafe: the cut repeats, and is named
	d := newFakeDoor(t, nil)
	sink := filepath.Join(t.TempDir(), "artifacts.tar")
	if _, err := CallSink(d.binding, proto.Request{Op: "job.artifacts"}, sink, 6*time.Second); err != nil {
		t.Fatalf("a clean channel: %v", err)
	}
	t.Setenv("FAKE_CUT", "1")
	_, err := CallSink(d.binding, proto.Request{Op: "job.artifacts"}, sink, 6*time.Second)
	var un *Unreachable
	if !errors.As(err, &un) {
		t.Fatalf("a cut stream: %v (%T), want *Unreachable", err, err)
	}
	for _, want := range []string{"job.artifacts: the stream was cut short: ", "fabd door u@door.example:8724", "rc 255"} {
		if !strings.Contains(un.Error(), want) {
			t.Errorf("the error %q does not say %q", un.Error(), want)
		}
	}
}
