package sock

import (
	"encoding/json"
	"errors"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"syscall"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// fullQueue listens at a fresh path with a queue of one and fills it, as a swap does
// behind a socket the service manager holds: nothing accepts while the next front
// starts. -> the path and the error a further connect gets.
func fullQueue(t *testing.T) (string, error) {
	t.Helper()
	if runtime.GOOS != "linux" {
		t.Skip("linux AF_UNIX EAGAIN backlog")
	}
	dir, err := os.MkdirTemp("", "fq")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	path := filepath.Join(dir, "s.sock")
	fd, err := syscall.Socket(syscall.AF_UNIX, syscall.SOCK_STREAM, 0)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { syscall.Close(fd) })
	if err := syscall.Bind(fd, &syscall.SockaddrUnix{Name: path}); err != nil {
		t.Fatal(err)
	}
	if err := syscall.Listen(fd, 0); err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 16; i++ {
		c, err := net.DialTimeout("unix", path, time.Second)
		if err != nil {
			return path, err
		}
		t.Cleanup(func() { c.Close() })
	}
	t.Fatal("the queue never filled")
	return "", nil
}

func TestAFullQueueIsASwapAndIsWaitedOut(t *testing.T) {
	path, err := fullQueue(t)
	if !errors.Is(err, syscall.EAGAIN) {
		t.Fatalf("a connect past a full queue said %v, not EAGAIN", err)
	}
	if !Restarting(path, err) {
		t.Fatalf("Restarting(%v) = false: a hook would miss at once across a swap", err)
	}
	began := time.Now()
	_, waited, tries, err := DialWait(path, 200*time.Millisecond, 300*time.Millisecond, 50*time.Millisecond, nil)
	if err == nil || tries < 2 || waited <= 0 {
		t.Fatalf("DialWait on a full queue: tries %d, waited %v, err %v; want retries inside the patience", tries, waited, err)
	}
	if took := time.Since(began); took > 2*time.Second {
		t.Fatalf("DialWait took %v, past its patience", took)
	}
}

func TestAnUnrelatedErrnoStillFailsAtOnce(t *testing.T) {
	dir, err := os.MkdirTemp("", "fq")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	path := filepath.Join(dir, "s.sock")
	l, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { l.Close() })
	if err := os.Chmod(path, 0); err != nil {
		t.Fatal(err)
	}
	if os.Geteuid() == 0 {
		t.Skip("root connects whatever the mode")
	}
	_, waited, tries, err := DialWait(path, 200*time.Millisecond, 300*time.Millisecond, 50*time.Millisecond, nil)
	if !errors.Is(err, syscall.EACCES) || tries != 1 || waited != 0 {
		t.Fatalf("DialWait on a socket it may not open: tries %d, waited %v, err %v; want EACCES at once", tries, waited, err)
	}
	if Restarting(path, err) {
		t.Fatal("Restarting(EACCES) = true")
	}
}

// A socket that is gone in a root no fleetd ever served is a miss, not a
// restart: the dial fails at once instead of spending the caller's whole
// patience on a daemon that is not coming back (task/11908: the scale gate
// measured 2 s on the first call to a dead root).
func TestAGoneSocketInAStorelessRootFailsAtOnce(t *testing.T) {
	dir, err := os.MkdirTemp("", "dead")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	path := filepath.Join(dir, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		t.Fatal(err)
	}
	_, dialErr := Dial(path, 200*time.Millisecond)
	if !errors.Is(dialErr, syscall.ENOENT) {
		t.Fatalf("dial to a missing socket said %v, not ENOENT", dialErr)
	}
	if Restarting(path, dialErr) {
		t.Fatal("Restarting(ENOENT in a root with no store) = true: a hook would wait out its patience for nothing")
	}
	began := time.Now()
	_, waited, tries, err := DialWait(path, 200*time.Millisecond, 2*time.Second, 50*time.Millisecond, nil)
	if took := time.Since(began); err == nil || tries != 1 || waited != 0 || took > 200*time.Millisecond {
		t.Fatalf("DialWait on a storeless root: tries %d, waited %v, took %v, err %v; want ENOENT at once", tries, waited, took, err)
	}
}

// A socket that is gone in a root fleetd has served is a restart: the estate's
// store is still there, so the wait is kept and the next front answers.
func TestAGoneSocketInAServedRootIsWaitedOut(t *testing.T) {
	dir, err := os.MkdirTemp("", "served")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	path := filepath.Join(dir, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		t.Fatal(err)
	}
	// fleetd/storage.py's store file: what a root that has served keeps.
	if err := os.WriteFile(filepath.Join(dir, estateStore), []byte("store"), 0o600); err != nil {
		t.Fatal(err)
	}
	_, dialErr := Dial(path, 200*time.Millisecond)
	if !errors.Is(dialErr, syscall.ENOENT) {
		t.Fatalf("dial to a missing socket said %v, not ENOENT", dialErr)
	}
	if !Restarting(path, dialErr) {
		t.Fatal("Restarting(ENOENT in a served root) = false: a hook would miss at once across a restart")
	}
	began := time.Now()
	_, waited, tries, err := DialWait(path, 200*time.Millisecond, 300*time.Millisecond, 50*time.Millisecond, nil)
	if err == nil || tries < 2 || waited <= 0 {
		t.Fatalf("DialWait in a served root: tries %d, waited %v, err %v; want retries inside the patience", tries, waited, err)
	}
	if took := time.Since(began); took > 2*time.Second {
		t.Fatalf("DialWait took %v, past its patience", took)
	}
}

// servedRoot is a state root a front has served: the socket's directory, and
// fleetd/storage.py's store, which every started front leaves.
func servedRoot(t *testing.T) (state, sockPath string) {
	t.Helper()
	// A short root of its own: the node's job tmpdir is deep enough that <dir>/run/fleetd.sock passes
	// struct sockaddr_un.sun_path (108 bytes), and the dial then fails EINVAL rather than testing anything.
	state, err := os.MkdirTemp("", "srv")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(state) })
	sockPath = filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, estateStore), []byte("store"), 0o600); err != nil {
		t.Fatal(err)
	}
	return state, sockPath
}

// phaseRecord writes the phase a resident publishes about itself
// (fleetd/ready.py `publish_phase`), naming `pid` (this process unless the
// case plants another) as the resident.
func phaseRecord(t *testing.T, stateRoot, phase string, pid int) {
	t.Helper()
	if runtime.GOOS != "linux" {
		t.Skip("linux /proc phase records")
	}
	boot, err := os.ReadFile("/proc/sys/kernel/random/boot_id")
	if err != nil {
		t.Fatal(err)
	}
	if pid == 0 {
		pid = os.Getpid()
	}
	raw, err := json.Marshal(map[string]any{"pid": pid, "boot_id": strings.TrimSpace(string(boot)),
		"start_ticks": startTicks(pid), "phase": phase, "since": 0})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(stateRoot, phaseFile), raw, 0o600); err != nil {
		t.Fatal(err)
	}
}

// aDeadPID is a pid this boot has finished with: a child that ran and was
// waited for, so /proc/<pid> is gone unless the kernel hands the number out
// again (which the record's start tick would then catch).
func aDeadPID(t *testing.T) int {
	t.Helper()
	if runtime.GOOS != "linux" {
		t.Skip("linux /proc phase records")
	}
	cmd := exec.Command("/bin/true")
	if err := cmd.Run(); err != nil {
		t.Fatal(err)
	}
	return cmd.Process.Pid
}

// silentFront listens at the state root's socket and admits every dial without
// answering it: the socket the service manager holds while no resident serves,
// or a resident that took the connection and did not answer.
func silentFront(t *testing.T, sockPath string) (stop func()) {
	t.Helper()
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	var mu sync.Mutex
	var held []net.Conn
	done := make(chan struct{})
	go func() {
		defer close(done)
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			mu.Lock()
			held = append(held, conn)
			mu.Unlock()
		}
	}()
	return func() {
		ln.Close()
		<-done
		mu.Lock()
		for _, conn := range held {
			conn.Close()
		}
		mu.Unlock()
	}
}

// A hello the front did not answer is the caller's own answer, except inside a
// front's start window: there the manager holds the socket, so the dial is
// admitted at once and nothing can answer until the resident serves. The
// resident's own published phase is what tells the two apart (task/12029).
func TestAHelloDeadlineWhileTheFrontStartsIsARestart(t *testing.T) {
	state, sockPath := servedRoot(t)
	phaseRecord(t, state, phaseStarting, 0)
	stop := silentFront(t, sockPath)
	defer stop()
	_, err := Dial(sockPath, 100*time.Millisecond)
	if !errors.Is(err, os.ErrDeadlineExceeded) {
		t.Fatalf("dial said %v, not one hello deadline", err)
	}
	if !Restarting(sockPath, err) {
		t.Fatal("Restarting(a hello deadline while the front says starting) = false: the hook would miss the front it is queued for")
	}
	if !Starting(sockPath) {
		t.Fatal("Starting = false for a live resident that says starting")
	}
}

// The same hello deadline against a resident that says it is ready is a stall,
// not a restart: waiting cannot help a front that is up and did not answer.
func TestAHelloDeadlineToAReadyFrontIsTheCallersAnswer(t *testing.T) {
	state, sockPath := servedRoot(t)
	phaseRecord(t, state, phaseReady, 0)
	stop := silentFront(t, sockPath)
	defer stop()
	_, err := Dial(sockPath, 100*time.Millisecond)
	if !errors.Is(err, os.ErrDeadlineExceeded) {
		t.Fatalf("dial said %v, not one hello deadline", err)
	}
	if Restarting(sockPath, err) {
		t.Fatal("Restarting(hello deadline, front says ready) = true: a stalled front would be waited out")
	}
	if Starting(sockPath) {
		t.Fatal("Starting = true for a resident that says ready")
	}
}

// A front on its way out says "stopping": its writer is still live through the
// close, but it is not a resident a caller should spend its hello on. The start
// window is open for it (a start is due behind the socket) and it is not itself
// a start (Starting stays false), so the caller waits for the next resident
// rather than answering against the one leaving (task/12029).
func TestAHelloDeadlineWhileTheFrontStopsIsARestart(t *testing.T) {
	state, sockPath := servedRoot(t)
	phaseRecord(t, state, phaseStopping, 0)
	stop := silentFront(t, sockPath)
	defer stop()
	_, err := Dial(sockPath, 100*time.Millisecond)
	if !errors.Is(err, os.ErrDeadlineExceeded) {
		t.Fatalf("dial said %v, not one hello deadline", err)
	}
	if !Restarting(sockPath, err) {
		t.Fatal("Restarting(a hello deadline while the front says stopping) = false: the hook would miss the front coming")
	}
	if Starting(sockPath) {
		t.Fatal("Starting = true for a front that says stopping: only a start is a start")
	}
}

// A record left by a front this boot has replaced names a process that is gone:
// it is no live resident, so the wait is taken (a start is due) and the record's
// own words never make it look alive.
func TestAStalePhaseRecordIsNoLiveResident(t *testing.T) {
	state, sockPath := servedRoot(t)
	phaseRecord(t, state, phaseReady, aDeadPID(t))
	stop := silentFront(t, sockPath)
	defer stop()
	if Starting(sockPath) {
		t.Fatal("Starting = true for a record whose writer is gone")
	}
	_, err := Dial(sockPath, 100*time.Millisecond)
	if !errors.Is(err, os.ErrDeadlineExceeded) {
		t.Fatalf("dial said %v, not one hello deadline", err)
	}
	if !Restarting(sockPath, err) {
		t.Fatal("Restarting(hello deadline, no live resident) = false: no record reads as no resident, not as ready")
	}
}

// A start window with no record at all is the flip's own gap: the manager holds
// the socket and the next resident has not written anything yet.
func TestAHelloDeadlineWithNoRecordIsAStart(t *testing.T) {
	_, sockPath := servedRoot(t)
	stop := silentFront(t, sockPath)
	defer stop()
	_, err := Dial(sockPath, 100*time.Millisecond)
	if !errors.Is(err, os.ErrDeadlineExceeded) || !Restarting(sockPath, err) {
		t.Fatalf("dial %v, Restarting %v; want a restart inside the gap", err, Restarting(sockPath, err))
	}
	if Starting(sockPath) {
		t.Fatal("Starting = true with no record: the down hold would never be consulted")
	}
}

// DialWait rides the start window out: the resident comes up 300 ms late and
// answers the retry, where today the first hello deadline is the hook's miss.
func TestDialWaitRidesOutAHelloDeadlineWhileTheFrontStarts(t *testing.T) {
	state, sockPath := servedRoot(t)
	phaseRecord(t, state, phaseStarting, 0)
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	defer ln.Close()
	// Nothing accepts for 300 ms — the dials queue in the manager's backlog —
	// and then the resident serves: one hello answered per connection.
	go func() {
		time.Sleep(300 * time.Millisecond)
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				var hello map[string]any
				if proto.ReadFrame(c, &hello) != nil {
					return
				}
				_ = proto.WriteFrame(c, proto.HelloAck{OK: true, MinProto: proto.Version, MaxProto: proto.Version})
			}(conn)
		}
	}()
	began := time.Now()
	c, waited, tries, err := DialWait(sockPath, 100*time.Millisecond, 2*time.Second, 50*time.Millisecond, nil)
	took := time.Since(began)
	if err != nil {
		t.Fatalf("DialWait gave up in %v: %v", took, err)
	}
	c.Close()
	if tries < 2 || waited <= 0 {
		t.Fatalf("tries %d, waited %v; want a retry past the first hello deadline", tries, waited)
	}
	if took < 300*time.Millisecond || took > 2*time.Second {
		t.Fatalf("answered in %v, want inside the patience and not before the resident served", took)
	}
}

// The patience is not spent on a front that says it is ready and does not
// answer: one hello deadline ends it, as today.
func TestDialWaitDoesNotSpendItsPatienceOnAReadyFrontThatNeverAnswers(t *testing.T) {
	state, sockPath := servedRoot(t)
	phaseRecord(t, state, phaseReady, 0)
	stop := silentFront(t, sockPath)
	defer stop()
	began := time.Now()
	_, waited, tries, err := DialWait(sockPath, 100*time.Millisecond, 2*time.Second, 50*time.Millisecond, nil)
	took := time.Since(began)
	if err == nil || !errors.Is(err, os.ErrDeadlineExceeded) {
		t.Fatalf("DialWait said %v, want the hello deadline", err)
	}
	if tries != 1 || waited != 0 {
		t.Fatalf("tries %d, waited %v; a front that says ready is not waited out", tries, waited)
	}
	if took > time.Second {
		t.Fatalf("took %v, want one hello deadline", took)
	}
}

// The patience is the caller's whole deadline, not patience plus a hello: each
// try's hello is cut to what is left, so a front whose start window is longer
// than the hello still ends the wait inside the caller's patience.
func TestDialWaitEndsInsideItsPatienceWhenTheHelloOutlivesIt(t *testing.T) {
	state, sockPath := servedRoot(t)
	phaseRecord(t, state, phaseStarting, 0)
	stop := silentFront(t, sockPath)
	defer stop()
	began := time.Now()
	_, _, tries, err := DialWait(sockPath, 5*time.Second, 700*time.Millisecond, 50*time.Millisecond, nil)
	took := time.Since(began)
	if err == nil {
		t.Fatal("DialWait answered a front that never answers")
	}
	if took > 900*time.Millisecond {
		t.Fatalf("waited %v for a 700 ms patience and a 5 s hello", took)
	}
	// One attempt is all the patience holds: the first hello was cut to it, so
	// there is no budget left to retry with, and the caller gets its answer now.
	if tries != 1 {
		t.Fatalf("tries %d: a hello cut to the patience leaves nothing to retry in", tries)
	}
}
