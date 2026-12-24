package fabclient

import (
	"bytes"
	"encoding/base64"
	"fmt"
	"maps"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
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
		if ReadFrame(conn, &open) != nil || WriteFrame(conn, okReply(map[string]any{"max_jobs": carrierWidth})) != nil {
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
			if ReadFrame(conn, &frame) != nil {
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
				WriteFrame(conn, okReply(answer))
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
						WriteFrame(conn, okReply(map[string]any{"id": frame["id"],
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
// (client.lost_grace_s), and a carrier that kept waiting would hold a lost client's job forever.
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

// A fabd that ends the carrier's stream (a restart) costs the follows one new channel, not one each, and none its answer.
func TestCarrierComesBackAfterFabdDropsIt(t *testing.T) {
	d := newCarrierDoor(t, 1)
	var dropped atomic.Bool
	d.mu.Lock()
	d.cut = func() bool { return d.asked(carrierJob(3)) > 1 && dropped.CompareAndSwap(false, true) }
	d.mu.Unlock()
	jobs := []string{carrierJob(1), carrierJob(2), carrierJob(3)}
	wait := followAll(t, d, jobs)
	until(t, "the stream was dropped and opened again", func() bool { return dropped.Load() && d.bridges.Load() == 2 })
	d.finish(jobs...)
	wait()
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
		WriteFrame(conn, map[string]any{"op": "hello"})
		var reply map[string]any
		return ReadFrame(conn, &reply)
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
	saved := ending.Swap(false) // an earlier test may have ended this process's sharing
	t.Cleanup(func() { ending.Store(saved) })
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
// danger: false-green: a red line lost or doubled at a restart is one the landing engine never reads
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
