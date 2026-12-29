package fabd

import (
	"bytes"
	"context"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"maps"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// carrierDoor is a fake door whose fabd holds a stream's waits side by side, each until its job changes, its timeout
// passes or it is cancelled, as fabd does.
type carrierDoor struct {
	*fakeDoor
	bridges  atomic.Int32
	served   chan struct{} // closed once the last carrier has ended by itself
	mu       sync.Mutex
	features []string
	asks     map[string]int
	held     map[string]int
	finished map[string]bool
	cut      func() bool // drop this stream now
	reads    []map[string]any
	log      func(frame map[string]any) map[string]any // the answer to a log read, or nil to drop its stream
}

const carrierWidth = 16

func newCarrierDoor(t *testing.T, idle int) *carrierDoor {
	t.Helper()
	d := &carrierDoor{fakeDoor: newFakeDoor(t, map[string]any{"wait_carrier_s": idle, "follow_reconnect_window_ms": 50, "follow_reconnect_cap_ms": 50}),
		features: []string{WaitMuxFeature, WaitMuxFollowFeature, WaitMuxHeldFeature},
		asks:     map[string]int{}, held: map[string]int{}, finished: map[string]bool{}, cut: func() bool { return false }}
	stop := serveFollowerPeer(t, time.Now().Add(60*time.Second), &d.bridges, func(conn net.Conn, done <-chan struct{}) {
		d.mu.Lock()
		features := d.features
		d.mu.Unlock()
		if !followerHello(t, conn, okReply(map[string]any{"features": features})) {
			return
		}
		var open map[string]any
		if proto.ReadFrame(conn, &open) != nil || proto.WriteFrame(conn, okReply(map[string]any{"max_jobs": carrierWidth})) != nil {
			return
		}
		var waits sync.WaitGroup
		var write sync.Mutex
		gone := make(chan struct{})
		defer waits.Wait()
		defer close(gone)
		cancels := map[string]chan struct{}{}
		for {
			var frame map[string]any
			if proto.ReadFrame(conn, &frame) != nil {
				return
			}
			id := PyStr(frame["id"])
			if frame["op"] == "cancel" {
				close(cancels[id])
				continue
			}
			job := Str(frame["job"])
			if frame["op"] == "log" {
				d.mu.Lock()
				d.reads = append(d.reads, frame)
				answer := d.log(frame)
				d.mu.Unlock()
				if answer == nil {
					return // this fabd restarts
				}
				answer["id"] = frame["id"]
				write.Lock()
				proto.WriteFrame(conn, okReply(answer))
				write.Unlock()
				continue
			}
			cancelled := make(chan struct{})
			cancels[id] = cancelled
			d.mu.Lock()
			d.asks[job]++
			d.held[job]++
			d.mu.Unlock()
			if d.cutNow() {
				d.let(job)
				return
			}
			waits.Add(1)
			go func() {
				defer waits.Done()
				defer d.let(job)
				end := time.Now().Add(time.Duration(NumInt(frame["timeout_ms"])) * time.Millisecond)
				for {
					d.mu.Lock()
					over := d.finished[job]
					d.mu.Unlock()
					revision, state := int64(1), "RUNNING"
					if over {
						revision, state = 2, "SUCCEEDED"
					}
					if frame["seen_revision"] == nil || NumInt(frame["seen_revision"]) != revision || !time.Now().Before(end) {
						write.Lock()
						defer write.Unlock()
						proto.WriteFrame(conn, okReply(map[string]any{"id": frame["id"],
							"job": jobDoc(state, map[string]any{"job_id": job, "revision": revision, "terminal": over})}))
						return
					}
					select {
					case <-done:
						return
					case <-gone:
						return
					case <-cancelled:
						return
					case <-time.After(5 * time.Millisecond):
					}
				}
			}()
		}
	})
	savedExe, savedRun, savedEnding := carrierExe, runCarrier, ending.Swap(false) // an earlier test may have ended this process's sharing
	var carriers sync.WaitGroup
	d.served = make(chan struct{})
	carrierExe = func() string { return "/release/bin/fabclient" }
	var once sync.Once
	runCarrier = func(path, exe string, spec carrierSpec) {
		carriers.Add(1)
		go func() {
			defer carriers.Done()
			defer once.Do(func() { close(d.served) })
			if err := serveCarrier(path, spec); err != nil {
				t.Errorf("carrier: %v", err)
			}
		}()
	}
	t.Cleanup(func() {
		stop()
		carriers.Wait()
		carrierExe, runCarrier = savedExe, savedRun
		ending.Store(savedEnding)
	})
	return d
}

func (d *carrierDoor) cutNow() bool {
	d.mu.Lock()
	cut := d.cut
	d.mu.Unlock()
	return cut()
}

func (d *carrierDoor) let(job string) {
	d.mu.Lock()
	defer d.mu.Unlock()
	d.held[job]--
}

func (d *carrierDoor) holds(job string) int {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.held[job]
}

func (d *carrierDoor) asked(job string) int {
	d.mu.Lock()
	defer d.mu.Unlock()
	return d.asks[job]
}

func (d *carrierDoor) finish(jobs ...string) {
	d.mu.Lock()
	defer d.mu.Unlock()
	for _, job := range jobs {
		d.finished[job] = true
	}
}

func carrierJob(n int) string { return fmt.Sprintf("job_%024x", n) }

// until waits for ok, a condition another goroutine or process brings about.
func until(t *testing.T, what string, ok func() bool) {
	t.Helper()
	for end := time.Now().Add(20 * time.Second); !ok(); time.Sleep(5 * time.Millisecond) {
		if time.Now().After(end) {
			t.Fatal("not within 20 s: " + what)
		}
	}
}

func followAll(t *testing.T, d *carrierDoor, jobs []string) (wait func()) {
	t.Helper()
	var follows sync.WaitGroup
	for _, job := range jobs {
		follows.Add(1)
		go func() {
			defer follows.Done()
			b := *d.binding
			final, err := Follow(&b, "proj", job, true)
			if err != nil || final["job_id"] != job || final["state"] != "SUCCEEDED" {
				t.Errorf("follow of %s ended %v (%v)", job, final, err)
			}
		}()
	}
	return follows.Wait
}

// Forty jobs followed at once are held on as few channels as fabd's sixteen waits a stream allow; with no carrier each held
// its own ssh client and door bridge for as long as it ran. Each job is asked for once and then held, never polled. A
// second follow of a job, and jobs still running when others end, are answered too. A fabd that answers a stream's waits
// one after another gets no carrier's stream: each follow goes itself, beside the one hello of each carrier that asked (on a
// slow machine a carrier ends idle before the last follow comes, and another starts).
func TestFollowedJobsShareTheirChannels(t *testing.T) {
	for _, row := range []struct {
		name    string
		idle    int
		held    bool
		atLeast int
		atMost  int32
	}{{"carrier", 1, true, 3, 3}, {"switched off", 0, true, 41, 41}, {"one wait at a time", 1, false, 41, 45}} {
		t.Run(row.name, func(t *testing.T) {
			d := newCarrierDoor(t, row.idle)
			if !row.held {
				d.features = d.features[:2]
			}
			var jobs []string
			for n := range 40 {
				jobs = append(jobs, carrierJob(n))
			}
			wait := followAll(t, d, append([]string{jobs[0]}, jobs...))
			until(t, "every job is waited for", func() bool {
				for _, job := range jobs {
					if d.asked(job) < 2 || d.holds(job) == 0 {
						return false
					}
				}
				return int(d.bridges.Load()) >= row.atLeast
			})
			if row.atMost == 3 {
				time.Sleep(200 * time.Millisecond)
				for _, job := range jobs {
					if got := d.asked(job); got != 2 {
						t.Fatalf("%s, which did not change, was asked for %d times: once for its state, then held", job, got)
					}
				}
			}
			d.finish(jobs[20:]...)
			d.finish(jobs[:20]...)
			wait()
			if got := d.bridges.Load(); got > row.atMost {
				t.Fatalf("41 follows of 40 jobs opened %d door bridges, want at most %d", got, row.atMost)
			}
		})
	}
}

// A follower that is gone is no reason to wait for its job: fabd ends an attached job once nobody waits on it
// (its grace (30 min)), and a carrier that kept waiting would hold a lost client's job forever.
func TestCarrierWaitsOnlyForJobsSomebodyFollows(t *testing.T) {
	d := newCarrierDoor(t, 1)
	stay, leave := carrierJob(1), carrierJob(2)
	wait := followAll(t, d, []string{stay})
	b, end := FollowScope(d.binding, "proj")
	left := make(chan error, 1)
	go func() {
		_, err := CallFollowing(b, fixtureWait(leave, 1))
		left <- err
	}()
	until(t, "both jobs are held", func() bool { return d.asked(stay) > 1 && d.asked(leave) > 1 && d.holds(leave) == 1 })
	end()
	if err := <-left; err == nil {
		t.Fatal("the closed follow got an answer")
	}
	until(t, "the job nobody follows is let go", func() bool { return d.holds(leave) == 0 })
	if d.holds(stay) != 1 {
		t.Fatal("the job still followed was let go with it")
	}
	d.finish(stay)
	wait()
	if d.bridges.Load() != 1 {
		t.Fatalf("%d door bridges, want 1", d.bridges.Load())
	}
}

func TestCarrierComesBackAfterFabdDropsIt(t *testing.T) {
	d := newCarrierDoor(t, 1)
	var restart, dropped atomic.Bool
	d.mu.Lock()
	d.cut = func() bool { return restart.Load() && dropped.CompareAndSwap(false, true) }
	d.mu.Unlock()
	jobs := []string{carrierJob(1), carrierJob(2), carrierJob(3)}
	// A failure below still ends the follows, and with them the carrier this test's end waits for.
	end := func(wait func()) { t.Cleanup(func() { d.finish(jobs...); wait() }) }
	wait := followAll(t, d, jobs[:2])
	end(wait)
	until(t, "the first two jobs are held", func() bool { return d.asked(jobs[0]) > 1 && d.asked(jobs[1]) > 1 })
	late, err := net.Dial("unix", carrierPath(d.binding, carrierExe()))
	if err != nil {
		t.Fatal(err)
	}
	defer late.Close()
	late.SetDeadline(time.Now().Add(20 * time.Second))
	say := func(doc map[string]any) map[string]any {
		t.Helper()
		var reply map[string]any
		if err := proto.WriteFrame(late, doc); err != nil {
			t.Fatalf("a follower that was still opening: %v", err)
		}
		if err := proto.ReadFrame(late, &reply); err != nil {
			t.Fatalf("a follower that was still opening: %v", err)
		}
		return reply
	}
	say(map[string]any{"op": "hello"})
	t.Setenv("TMPDIR", filepath.Join(t.TempDir(), "gone")) // the one that started the carrier has ended, and its folder with it
	restart.Store(true)
	last := followAll(t, d, jobs[2:]) // its first wait meets the restart
	end(last)
	until(t, "the stream was dropped and opened again", func() bool { return dropped.Load() && d.bridges.Load() >= 2 })
	if reply := say(map[string]any{"op": waitMuxOp, "project": "proj"}); reply["ok"] != true {
		t.Fatalf("a follower that was still opening was answered %v", reply)
	}
	d.finish(jobs...)
	wait()
	last()
	if got := d.bridges.Load(); got != 2 {
		t.Fatalf("%d door bridges over one restart, want 2", got)
	}
}

// The carrier ends by itself once the last follower has left, and takes its channel and its socket with it.
func TestCarrierEndsAfterItsLastFollower(t *testing.T) {
	d := newCarrierDoor(t, 1)
	job := carrierJob(1)
	wait := followAll(t, d, []string{job})
	until(t, "the job is held", func() bool { return d.asked(job) > 1 })
	path := carrierPath(d.binding, carrierExe())
	time.Sleep(1500 * time.Millisecond) // longer than it may stand idle
	select {
	case <-d.served:
		t.Fatal("the carrier ended under a follower")
	default:
	}
	d.finish(job)
	wait()
	until(t, "the carrier ended", func() bool {
		select {
		case <-d.served:
			return true
		default:
			return false
		}
	})
	if _, err := os.Lstat(path); !os.IsNotExist(err) {
		t.Fatalf("it left its socket: %v", err)
	}
}

// Another user gets nothing from a carrier: its directory is closed to all but its owner, and one who reaches the socket
// all the same is closed unread. The follow then goes itself.
func TestCarrierServesOnlyItsOwnUser(t *testing.T) {
	d := newCarrierDoor(t, 1)
	job := carrierJob(1)
	wait := followAll(t, d, []string{job})
	until(t, "the job is held", func() bool { return d.asked(job) > 1 })
	path := carrierPath(d.binding, carrierExe())
	for name, want := range map[string]os.FileMode{filepath.Dir(path): 0o700 | os.ModeDir, path: 0o600 | os.ModeSocket} {
		if st, err := os.Lstat(name); err != nil || st.Mode() != want {
			t.Fatalf("%s: %v (%v), want %v", name, st.Mode(), err, want)
		}
	}
	hello := func() error {
		conn, err := net.Dial("unix", path)
		if err != nil {
			t.Fatal(err)
		}
		defer conn.Close()
		conn.SetDeadline(time.Now().Add(20 * time.Second))
		proto.WriteFrame(conn, map[string]any{"op": "hello"})
		var reply map[string]any
		return proto.ReadFrame(conn, &reply)
	}
	if err := hello(); err != nil {
		t.Fatalf("its own user got no hello: %v", err)
	}
	stranger.Store(true)
	defer stranger.Store(false)
	if err := hello(); err == nil {
		t.Fatal("another user got a hello")
	}
	d.finish(job)
	wait()

	stranger.Store(false)
	dir := filepath.Dir(path)
	if err := os.Chmod(dir, 0o750); err != nil {
		t.Fatal(err)
	}
	defer os.Chmod(dir, 0o700)
	if got := carrierPath(d.binding, carrierExe()); got != "" {
		t.Fatalf("a directory others may enter still names a carrier: %s", got)
	}
	if err := serveCarrier(path+"x", carrierSpec{Project: "proj", Door: d.binding.Gateway}); err == nil {
		t.Fatal("a carrier served from a directory others may enter")
	}
}

// stranger makes whoever dials a carrier another user.
var stranger atomic.Bool

func init() {
	real := peerUID
	peerUID = func(conn net.Conn) (int, bool) {
		uid, ok := real(conn)
		if stranger.Load() {
			uid++
		}
		return uid, ok
	}
}

// With no carrier to be had, a follow waits on a channel of its own.
func TestFollowWithoutACarrierGoesItself(t *testing.T) {
	d := newCarrierDoor(t, 1)
	runCarrier = func(string, string, carrierSpec) {}
	d.binding.Gateway.Tuned["master_unit_s"] = 1
	job := carrierJob(1)
	d.finish(job)
	followAll(t, d, []string{job})()
	if d.bridges.Load() != 1 {
		t.Fatalf("%d door bridges, want 1", d.bridges.Load())
	}
	if left, _ := filepath.Glob(controlBase + "/*/wait-*[0-9a-f]"); len(left) != 0 {
		t.Fatalf("a socket nobody serves was left: %v", left)
	}
}

// Both clients name a carrier alike, or each would run its own beside the other's: the same words stand in the other
// client's test.
func TestBothClientsNameACarrierAlike(t *testing.T) {
	b := newFakeDoor(t, map[string]any{"wait_carrier_s": 30}).binding
	b.Gateway.Hosts = []string{"a.example", "b.example"}
	got := carrierPath(&Binding{Project: "proj", Gateway: b.Gateway}, "/release/bin/fabclient")
	if want := fmt.Sprintf("%s/wait-81a7632ab0f1c5c1-04b6509c41023dce", controlDir()); got != want {
		t.Fatalf("carrier path %s, want %s", got, want)
	}
}

// A followed log comes through the carrier on the one stream it holds, and is whole across a fabd that drops it: read on
// from the byte reached, with nothing written twice. That it cannot be read for a while is said beside it, once. A fabd
// that holds no log reads is followed page by page.
// danger: release: a red line lost or doubled at a restart is one the landing engine never reads
func TestAFollowedLogIsWholeAcrossARestart(t *testing.T) {
	const whole = "one\ntwo\nred\n"
	d := newCarrierDoor(t, 1)
	d.features = append(d.features, LogWaitFeature)
	step := 0
	d.log = func(frame map[string]any) map[string]any {
		at := NumInt(frame["offset"])
		say := func(to int, more map[string]any) map[string]any {
			reply := map[string]any{"text": base64.StdEncoding.EncodeToString([]byte(whole[at:to])), "next": to, "attempt": "att_a", "state": "RUNNING", "ended": false}
			maps.Copy(reply, more)
			return reply
		}
		step++
		switch step {
		case 1:
			return say(4, nil)
		case 2:
			return nil
		case 3, 4:
			return say(4, map[string]any{"unread": "its node has not answered for 20 s"})
		case 5:
			return say(8, nil)
		}
		return say(len(whole), map[string]any{"ended": true, "job": jobDoc("FAILED", map[string]any{"job_id": carrierJob(1), "exit_code": 7})})
	}
	var out, said bytes.Buffer
	b := *d.binding
	code, err := FollowLog(&b, "proj", carrierJob(1), 0, &out, &said)
	if err != nil || code != 7 || out.String() != whole {
		t.Fatalf("exit %d (%v), printed %q; said %q", code, err, out.String(), said.String())
	}
	if n := strings.Count(said.String(), "cannot be read now"); n != 1 || !strings.Contains(said.String(), "is read again") {
		t.Fatalf("said %q", said.String())
	}
	if d.bridges.Load() != 2 {
		t.Fatalf("%d starts at the door, want one and one after the restart", d.bridges.Load())
	}
}

// A follow waits on the machine's carrier and starts no ssh of its own; the first one that
// finds none starts it, once.
func TestAFollowWaitsOnTheCarrier(t *testing.T) {
	d := newFakeDoor(t, map[string]any{"wait_carrier_s": 30})
	savedExe, savedRun := carrierExe, runCarrier
	t.Cleanup(func() { carrierExe, runCarrier = savedExe, savedRun })
	carrierExe = func() string { return "/release/bin/fabclient" }
	var starts int
	runCarrier = func(path, exe string, spec carrierSpec) {
		starts++
		if spec.Project != "proj" || spec.Door == nil || spec.Door.Host != "door.example" || exe != "/release/bin/fabclient" {
			t.Errorf("the carrier was started with %+v by %s", spec, exe)
		}
		listener, err := net.Listen("unix", path)
		if err != nil {
			t.Error(err)
			return
		}
		t.Cleanup(func() { listener.Close() })
		go func() {
			for {
				conn, err := listener.Accept()
				if err != nil {
					return
				}
				go serveFakeCarrier(conn)
			}
		}()
	}
	before, _ := os.ReadFile(d.log)
	var follows sync.WaitGroup
	for n := range 8 {
		follows.Add(1)
		go func() {
			defer follows.Done()
			b, job := *d.binding, fmt.Sprintf("job_%024x", n)
			if final, err := Follow(&b, "proj", job, true); err != nil || final["job_id"] != job || final["state"] != "SUCCEEDED" {
				t.Errorf("follow of %s ended %v (%v)", job, final, err)
			}
		}()
	}
	follows.Wait()
	if after, _ := os.ReadFile(d.log); string(after) != string(before) || starts != 1 {
		t.Fatalf("8 follows started %d carriers and this ssh: %s", starts, after[len(before):])
	}
}

func TestTheCarrierClosesADescriptorItsCallerHeld(t *testing.T) {
	if runtime.GOOS != "linux" { // the carrier is looked at through /proc, as this repo looks at a live process elsewhere
		t.Skip("no /proc on this platform")
	}
	control := controlDir() // the private directory the product's own carriers stand in, and the only one a carrier serves from
	if control == "" {
		t.Fatal("the control directory is not private and real")
	}
	path := filepath.Join(control, fmt.Sprintf("wait-carrier-task-15882-%d", os.Getpid())) // the control directory is shared: one carrier per path, so a second run at once is refused
	defer os.Remove(path)
	defer os.Remove(path + ".lock") // the carrier also leaves this; it runs after the defers that kill and wait, so the lock is free by then
	spec, err := json.Marshal(carrierSpec{Project: "proj", Door: &Door{Tuned: map[string]int64{"wait_carrier_s": 60}}})
	if err != nil {
		t.Fatal(err)
	}
	held, err := os.OpenFile(filepath.Join(t.TempDir(), "lock"), os.O_CREATE|os.O_RDWR, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	defer held.Close()
	if _, _, err := syscall.Syscall(syscall.SYS_FCNTL, held.Fd(), syscall.F_SETFD, 0); err != 0 {
		t.Fatal(err)
	}
	if closeOnExec(held.Fd()) {
		t.Fatalf("descriptor %d still carries close-on-exec: it would never reach the carrier", held.Fd())
	}
	cmd := exec.Command(os.Args[0], WaitCarrierVerb, path)
	cmd.Stdin, cmd.Dir = bytes.NewReader(spec), "/"
	cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true}
	cmd.Env = append(os.Environ(), "FABC_FAKE_SSH=", "-test.run=^$") // the child serves, it runs no test
	cmd.Stdout, cmd.Stderr = os.Stderr, os.Stderr                    // what it says on a refusal is evidence, and lands in the job's log
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	gone := make(chan error, 1)
	go func() { // the carrier serves until its door's idle, so it is here to be looked at
		gone <- cmd.Wait()
	}()
	defer func() { <-gone }()
	defer cmd.Process.Kill() // ends it at once: the carrier stands for client.wait_carrier_s
	for range 200 {          // the window startCarrier gives a carrier that is starting
		if carrierStands(context.Background(), cmd.Args[2]) {
			break
		}
		time.Sleep(20 * time.Millisecond)
	}
	rows, err := os.ReadDir(fmt.Sprintf("/proc/%d/fd", cmd.Process.Pid))
	if err != nil {
		t.Fatalf("the carrier is not serving: %v", err)
	}
	locked := inode(held.Name()) // the file the caller's flock stands on: the carrier must hold no handle on it
	for _, one := range rows {   // the number alone proves nothing: the carrier opens descriptors of its own
		if link, err := os.Readlink(fmt.Sprintf("/proc/%d/fd/%s", cmd.Process.Pid, one.Name())); err == nil && inode(link) == locked {
			t.Fatalf("the carrier holds descriptor %s on the file its caller locked: %s", one.Name(), link)
		}
	}
}

// inode is a file's number, 0 where it has none: a descriptor on an anon inode links to no path.
func inode(path string) uint64 {
	var st syscall.Stat_t
	if err := syscall.Lstat(path, &st); err != nil {
		return 0
	}
	return uint64(st.Ino)
}

// closeOnExec says whether a descriptor carries close-on-exec, read from the kernel's own word on it: exec hands a
// descriptor on only when it does not.
func closeOnExec(fd uintptr) bool {
	data, err := os.ReadFile(fmt.Sprintf("/proc/self/fdinfo/%d", fd))
	if err != nil {
		return false
	}
	for _, word := range strings.Fields(string(data)) {
		if value, ok := strings.CutPrefix(word, "flags:"); ok {
			flags, _ := strconv.ParseInt(value, 8, 64)
			return flags&syscall.O_CLOEXEC != 0
		}
	}
	return false
}

func serveFakeCarrier(conn net.Conn) {
	defer conn.Close()
	var hello, open map[string]any
	if proto.ReadFrame(conn, &hello) != nil ||
		proto.WriteFrame(conn, okReply(map[string]any{"features": []string{WaitMuxFeature, WaitMuxFollowFeature}})) != nil ||
		proto.ReadFrame(conn, &open) != nil || proto.WriteFrame(conn, okReply(map[string]any{"max_jobs": 8})) != nil {
		return
	}
	for {
		var wait map[string]any
		if proto.ReadFrame(conn, &wait) != nil {
			return
		}
		proto.WriteFrame(conn, okReply(map[string]any{"id": wait["id"], "job": map[string]any{"job_id": wait["job"],
			"state": "SUCCEEDED", "node": "n1", "revision": 2, "terminal": true, "exit_code": 0}}))
	}
}
