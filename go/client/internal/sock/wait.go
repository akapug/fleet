package sock

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"time"
)

// firstStep is the first backoff sleep after a refused dial; each later one
// doubles, capped at the caller's step.
const firstStep = 10 * time.Millisecond

// estateStore is fleetd/storage.py's store file (`Store._db_path`): the one
// file a fleetd estate has once it has served, and never removes. It is what
// tells a socket that is momentarily gone across a restart from a state root
// no fleetd ever ran in.
const estateStore = "state.sqlite3"

// phaseFile is the resident's own start phase, in the socket's state root
// beside the client's other files (hooks-dial-down, hook-holds.json): the one
// thing a caller that is not connected can read while the resident is not
// answering. fleetd/ready.py `publish_phase` writes it from the top of
// serve() and moves it to "ready" with the same witness that sends READY=1.
const phaseFile = "serve-phase.json"

// The phases fleetd/ready.py publishes (PHASE_STARTING, PHASE_READY, PHASE_STOPPING).
// phaseStopping is the close's own witness: serve()'s finally publishes it before
// it closes the first door, so a caller that dialled into a front on its way out
// reads "a start is coming". startWindow already covers it -- its live branch is
// `rec.Phase != phaseReady`, true for this word too -- and Starting stays false,
// so this constant is parity with the publisher, not a branch of its own.
const (
	phaseStarting = "starting"
	phaseReady    = "ready"
	phaseStopping = "stopping"
)

// servePhase is that record: what the resident says about itself, and enough
// to tell whether the process that said it is still the one running.
type servePhase struct {
	PID        int    `json:"pid"`
	BootID     string `json:"boot_id"`
	StartTicks uint64 `json:"start_ticks"`
	Phase      string `json:"phase"`
}

// readPhase reads the record. The state root is this account's own, but this
// is still a read of a path a caller names: a regular file of a bounded size,
// never a fifo or a directory that would make the hook wait on it.
func readPhase(sockPath string) (servePhase, bool) {
	var rec servePhase
	path := filepath.Join(StateRoot(sockPath), phaseFile)
	info, err := os.Lstat(path)
	if err != nil || !info.Mode().IsRegular() || info.Size() > 4096 {
		return rec, false
	}
	raw, err := os.ReadFile(path)
	if err != nil || json.Unmarshal(raw, &rec) != nil {
		return rec, false
	}
	return rec, true
}

// live says the record's writer is still the process that wrote it: the same
// pid, on the same boot, started at the same tick. A boot's pid numbers are
// reused, and a reused one belongs to a process started later, so the tick
// tells them apart. /proc missing (a client off Linux) is not live, which reads
// as "no resident" and keeps the caller's wait bounded rather than unbounded.
func (p servePhase) live() bool {
	if p.PID <= 0 || p.BootID == "" || p.StartTicks == 0 {
		return false
	}
	raw, err := os.ReadFile("/proc/sys/kernel/random/boot_id")
	if err != nil || strings.TrimSpace(string(raw)) != p.BootID {
		return false
	}
	return startTicks(p.PID) == p.StartTicks
}

// startTicks is the tick a pid started at: /proc/<pid>/stat field 22, the
// twentieth field after a comm that may itself hold spaces and parentheses.
// 0 when it cannot be read (the process is gone, or it is not this kernel's).
func startTicks(pid int) uint64 {
	raw, err := os.ReadFile(fmt.Sprintf("/proc/%d/stat", pid))
	if err != nil {
		return 0
	}
	end := strings.LastIndexByte(string(raw), ')')
	if end < 0 {
		return 0
	}
	fields := strings.Fields(string(raw[end+1:]))
	if len(fields) < 20 {
		return 0
	}
	ticks, err := strconv.ParseUint(fields[19], 10, 64)
	if err != nil {
		return 0
	}
	return ticks
}

// Starting says a live front that this boot started is in its start window: it
// published "starting" and the process that wrote the record is still that
// process. False when no record is there, when the writer is gone (a front
// replaced, killed or crashed), and when the writer says "ready". A caller
// reads "no record" as no resident rather than as a start: the two are the same
// answer to the wait's question (a start is due or under way behind the socket
// the manager holds) and different answers to the down hold's.
func Starting(sockPath string) bool {
	rec, ok := readPhase(sockPath)
	return ok && rec.live() && rec.Phase == phaseStarting
}

// DialDownFile sits in the state root beside hooks-unanswered.jsonl; its mtime
// marks when a dial wait ran out or a ready front left a hello unanswered.
const DialDownFile = "hooks-dial-down"

// MarkDown touches DialDownFile in the socket's state root; any failure is silent.
func MarkDown(sockPath string) {
	name := filepath.Join(StateRoot(sockPath), DialDownFile)
	now := time.Now()
	if os.Chtimes(name, now, now) == nil {
		return
	}
	if f, err := os.OpenFile(name, os.O_WRONLY|os.O_CREATE, 0o600); err == nil {
		f.Close()
	}
}

// startWindow answers the question a hello deadline asks: may this be a front
// that is starting or not yet up rather than one that is up and not answering?
// A live resident answers for itself; with no live writer (a flip's gap before
// the next process has published anything, or a record this boot has replaced)
// only an estate fleetd has served is a start, the same line `Restarting` draws
// for a gone socket: a storeless root is a wrong path, and waiting on it spends
// a hook's whole patience for nothing.
func startWindow(sockPath string) bool {
	rec, ok := readPhase(sockPath)
	if ok && rec.live() {
		return rec.Phase != phaseReady
	}
	return servedEstate(sockPath)
}

// servedEstate says the socket's root is one fleetd has served: the run
// directory is there and the estate's store file is beside it, which a restart
// never removes.
func servedEstate(sockPath string) bool {
	info, err := os.Stat(filepath.Dir(sockPath))
	if err != nil || !info.IsDir() {
		return false
	}
	store, err := os.Stat(filepath.Join(StateRoot(sockPath), estateStore))
	return err == nil && !store.IsDir()
}

// Restarting says whether a dial error is what a fleetd restart looks like
// from outside: a socket that is gone inside an estate fleetd has served, the
// file there and nobody listens, or a connection dropped before the hello was
// answered. A connect that finds the listen queue full (EAGAIN) is one too:
// only a swap queues dials while no front accepts them, behind a socket the
// service manager holds. A hello the front did not answer in its deadline is
// one when the front's own published phase says a start is under way or due,
// and not when a live resident that says it is ready left it unanswered: that
// is a stall, not a restart, and waiting cannot help it (task/12029). Nothing
// was sent on either, so a retry can never apply a request twice. A refused
// handshake, a version floor, a missing run directory and a gone socket in a
// root that holds no store are not restarts and are never retried.
func Restarting(sockPath string, err error) bool {
	switch {
	case errors.Is(err, syscall.ENOENT):
		// A restart unlinks the socket, never its directory or its store: a
		// missing directory is a wrong path or a removed state root, and so is
		// a directory whose estate has no store. A front the service manager
		// holds the socket for (routes.json "activation": "socket") keeps the
		// path across every restart, so ENOENT is never a restart there either.
		// Waiting on either costs a hook its whole patience for nothing (the
		// scale gate measured 2 s on the first call to a dead root).
		return servedEstate(sockPath)
	case errors.Is(err, syscall.ECONNREFUSED), errors.Is(err, syscall.ECONNRESET), errors.Is(err, syscall.EAGAIN),
		errors.Is(err, syscall.EPIPE), errors.Is(err, syscall.ENOTCONN), errors.Is(err, io.EOF), errors.Is(err, io.ErrUnexpectedEOF):
		return true
	case errors.Is(err, os.ErrDeadlineExceeded):
		// A connect, a hello or a read that ran out its deadline. The caller's
		// own deadline is its answer except while the front is starting: the
		// manager holds the socket across a flip, so the dial is admitted at once
		// and nothing answers until the next resident serves, and a 2000 ms
		// hello spent there was spent on a front that was coming (task/12029).
		// The front's published phase decides; a live resident that says it is
		// ready is not waited on.
		return startWindow(sockPath)
	}
	return false
}

// DialWait is Dial that rides out a fleetd restart. The first try is exactly
// Dial: when the socket is up it costs nothing more. A try that fails the way a
// restart fails (Restarting) is tried again after a backoff that starts at 10 ms
// and doubles, never sleeping longer than step, until patience is spent; then
// the last try's error is returned, the same one Dial gives today. mayWait, when
// set, is asked once, after the first such failure, whether to wait at all (a
// caller that already knows fleetd is down answers false and fails at once).
// waited is the time spent before the try that connected or failed last; tries
// counts every try. Each try's hello is cut to what is left of the patience, so
// the whole wait ends inside it: a front's start window can be given the
// caller's whole deadline (client/cmd/fleet/main.go runHook) and the call still
// never outlives the caller's patience.
func DialWait(sockPath string, hello, patience, step time.Duration, mayWait func() bool) (c *Client, waited time.Duration, tries int, err error) {
	began := time.Now()
	sleep := firstStep
	for {
		tries++
		tryHello := hello
		if patience > 0 && tryHello > patience-time.Since(began) {
			tryHello = patience - time.Since(began)
			if tryHello <= 0 {
				return nil, waited, tries, os.ErrDeadlineExceeded
			}
		}
		c, err = Dial(sockPath, tryHello)
		if err == nil || !Restarting(sockPath, err) {
			return c, waited, tries, err
		}
		if tries == 1 && mayWait != nil && !mayWait() {
			return nil, 0, tries, err
		}
		left := patience - time.Since(began)
		if left <= 0 || step <= 0 {
			return nil, waited, tries, err
		}
		if sleep > step {
			sleep = step
		}
		if sleep > left {
			sleep = left
		}
		time.Sleep(sleep)
		sleep *= 2
		waited = time.Since(began)
	}
}
