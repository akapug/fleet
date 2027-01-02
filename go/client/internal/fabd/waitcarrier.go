// One process that waits for every followed job of a key.
//
// A follow held an ssh client, a channel and a door bridge of its own for as long as its job ran, because its
// job.wait.mux stream carries only its own job (FollowScope).
//
// The carrier is this binary (`fabclient wait-carrier SOCKET`), one per key, door, project and release, started by the
// first follow that finds none. It puts the followed jobs side by side on as few streams as fabd's width allows, one held
// wait a job, so fabd is asked when a job is first followed, when it changed and when a wait's timeout ends, and never
// polled. A followed log goes through beside them, one held read a follower, each at its own byte. Follows reach it on a unix socket in the control directory, the private directory the shared ssh masters live in,
// and speak job.wait.mux to it; it answers only its own user. It reaches fabd exactly as a follow does, with the same key
// through the same door, and fabd still judges every wait. A follow with no carrier to talk to, or a fabd that answers a
// stream's waits one after another, waits on a channel of its own, as before.
package fabd

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/sock"
)

// WaitCarrierVerb is the word this binary runs a carrier under.
const WaitCarrierVerb = "wait-carrier"

const (
	carrierJobs   = 4096                  // the waits one follower's stream may hold
	carrierRest   = time.Second           // a job nobody waits for is let go after this: a follow asks again right after an answer
	carrierSole   = 5 * time.Minute       // how long a fabd that holds no waits side by side is taken at its word
	carrierDial   = 20 * time.Millisecond // between two looks for a carrier that is starting
	codeNoLogWait = "NO_LOG_WAIT"         // what a carrier says for a fabd that holds no log reads
	carrierSays   = 10 * time.Second      // a carrier that does not say hello within this is passed by
)

// carrierExe is the fabc-client beside this program, the one binary that carries waits, or "" where none stands.
// Both bin/fabc-client and bin/fleetc find it in the same release bin/ directory, while go test binaries (which have no
// sibling fabc-client) return "" instead of execing themselves recursively. A var so a test names its own.
var carrierExe = func() string {
	self, err := os.Executable()
	if err != nil {
		return ""
	}
	exe := filepath.Join(filepath.Dir(self), "fabc-client")
	if st, err := os.Stat(exe); err != nil || !st.Mode().IsRegular() || st.Mode().Perm()&0o111 == 0 {
		return ""
	}
	return exe
}

// carrierSpec is what a carrier is started with, one JSON object on its stdin.
type carrierSpec struct {
	Project string
	Door    *Door
}

// carrierPath names the carrier of b's key, door and project for the release exe is of, or "" when none may be shared. A
// release has carriers of its own, so a flip never leaves new clients on an old one.
func carrierPath(b *Binding, exe string) string {
	door := b.Gateway
	if door == nil || door.NoMux || doorSetting(door, "wait_carrier_s") <= 0 || ending.Load() {
		return ""
	}
	control, name := controlDir(), masterName(door.Identity)
	if control == "" || name == "" {
		return ""
	}
	sum := sha256.Sum256([]byte(strings.Join([]string{door.User, door.Host, strings.Join(door.Hosts, ","), door.Port,
		b.Project, os.Getenv("FAB_DOOR_MASTER"), exe}, "|")))
	path := fmt.Sprintf("%s/wait-%s-%s", control, name, hex.EncodeToString(sum[:])[:16])
	if len(path) > 107 {
		return ""
	}
	return path
}

// carried opens a wait stream on the carrier, starting one when none stands; nil where the follow must reach fabd itself.
func (m *waitMuxBinding) carried(ctx context.Context) *waitNegotiation {
	exe := carrierExe()
	if exe == "" || m.isCarrier || !peerUIDReads {
		return nil
	}
	path := carrierPath(&m.binding, exe)
	if path == "" || !carrierStands(ctx, path) && !startCarrier(ctx, path, exe, &m.binding) {
		return nil
	}
	got, err := negotiateWait(ctx, &Binding{Project: m.binding.Project, Socket: path}, m.need, carrierSays)
	if err != nil {
		return nil
	}
	if got.maxJobs == 0 { // its fabd offers no stream
		got.conn.close()
		return nil
	}
	return got
}

func carrierStands(ctx context.Context, path string) bool {
	conn, err := sock.DialUnix(ctx, net.Dialer{Timeout: time.Second}, path)
	if err != nil {
		return false
	}
	conn.Close()
	return true
}

// startCarrier starts the carrier at path and says whether it answers within client.ssh_master_unit_s. Of the follows
// that find none at once, one starts it and the others wait for it.
func startCarrier(ctx context.Context, path, exe string, b *Binding) bool {
	end := time.Now().Add(max(seconds(doorSetting(b.Gateway, "master_unit_s")), time.Second))
	start, err := os.OpenFile(path+".start", os.O_CREATE|os.O_RDWR|syscall.O_CLOEXEC, 0o600)
	if err != nil {
		return false
	}
	defer start.Close()
	if syscall.Flock(int(start.Fd()), syscall.LOCK_EX|syscall.LOCK_NB) == nil && !carrierStands(ctx, path) {
		runCarrier(path, exe, carrierSpec{Project: b.Project, Door: b.Gateway})
	}
	for !carrierStands(ctx, path) {
		if ctx.Err() != nil || time.Now().After(end) {
			return false
		}
		time.Sleep(carrierDial)
	}
	return true
}

// runCarrier runs exe as the carrier at path, in a unit of its own where there is one (masterUnit), so the end of the
// call that needed it first ends no other follow. A var so a test runs it in process.
var runCarrier = func(path, exe string, spec carrierSpec) {
	body, err := json.Marshal(spec)
	if err != nil {
		return
	}
	run := func(unit []string) error {
		argv := append(slices.Clip(unit), exe, WaitCarrierVerb, path)
		cmd := exec.Command(argv[0], argv[1:]...)
		cmd.Dir, cmd.Stdin = "/", bytes.NewReader(body)
		cmd.SysProcAttr = &syscall.SysProcAttr{Setsid: true}
		return cmd.Run()
	}
	go func() {
		if unit := masterUnit(); unit != nil && !masterUnitOff.Load() {
			began := time.Now()
			if run(unit) == nil || time.Since(began) > carrierSays {
				return // it served, or another one does
			}
		}
		_ = run(nil)
	}()
}

// What carries close-on-exec was opened by this process, since exec closes those. It is Go's own, the poller's above all:
// closing that ends the program with "epollwait on fd 3 failed with 9" as soon as it polls.
func closeInherited() {
	held, err := os.ReadDir("/proc/self/fd")
	if err != nil {
		return // no /proc: nothing known to inherit
	}
	for _, one := range held {
		fd, err := strconv.Atoi(one.Name())
		if err != nil || fd <= 2 {
			continue
		}
		flags, _, no := syscall.Syscall(syscall.SYS_FCNTL, uintptr(fd), syscall.F_GETFD, 0)
		if no == 0 && flags&syscall.FD_CLOEXEC == 0 {
			syscall.Close(fd)
		}
	}
}

// ServeWaitCarrier is the carrier: it reads its spec from in and serves path until no follow has been on it for
// client.wait_carrier_s. A second one for the same path ends at once.
func ServeWaitCarrier(path string, in io.Reader) int {
	closeInherited()
	var spec carrierSpec
	if err := json.NewDecoder(in).Decode(&spec); err != nil || spec.Door == nil || spec.Project == "" {
		errLine("a wait carrier needs its project and door on stdin")
		return 2
	}
	if err := serveCarrier(path, spec); err != nil {
		errLine("wait carrier: %v", err)
		return 1
	}
	return 0
}

func serveCarrier(path string, spec carrierSpec) error {
	if dir := controlDir(); dir == "" || filepath.Dir(path) != dir {
		return errors.New("it serves only from the private control directory")
	}
	lock, err := os.OpenFile(path+".lock", os.O_CREATE|os.O_RDWR|syscall.O_CLOEXEC, 0o600)
	if err != nil {
		return err
	}
	defer lock.Close()
	if syscall.Flock(int(lock.Fd()), syscall.LOCK_EX|syscall.LOCK_NB) != nil {
		return nil // another one serves this path
	}
	if err := os.Remove(path); err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}
	listener, err := net.Listen("unix", path)
	if err != nil {
		return err
	}
	defer listener.Close()
	if err := os.Chmod(path, 0o600); err != nil {
		return err
	}
	ctx, cancel := context.WithCancel(context.Background())
	pool := &waitPool{ctx: ctx, project: spec.Project, door: spec.Door, opening: make(chan struct{}, 1), streams: map[*pooledStream]bool{}}
	defer pool.close()
	defer cancel()
	c := &carrier{ctx: ctx, project: spec.Project, ask: pool.wait, log: pool.held, conns: map[*carrierConn]bool{}, jobs: map[string]*carriedJob{}, left: time.Now()}
	go func() {
		for {
			conn, err := listener.Accept()
			if err != nil {
				return
			}
			if uid, ok := peerUID(conn); !ok || uid != os.Getuid() {
				conn.Close() // another user: the directory is closed to them, and so is this
				continue
			}
			go c.serve(conn)
		}
	}()
	idle := max(seconds(doorSetting(spec.Door, "wait_carrier_s")), time.Second)
	for !c.over(idle) {
		time.Sleep(idle)
	}
	return nil
}

var errNoHeldWaits = errors.New("this fabd answers a stream's waits one after another")

// waitPool is the carrier's streams to fabd, each carrying as many waits as fabd said it may.
type waitPool struct {
	ctx     context.Context
	project string
	door    *Door
	opening chan struct{} // held by the one that opens a stream

	mu      sync.Mutex
	streams map[*pooledStream]bool
}

type pooledStream struct {
	binding *Binding
	stream  *waitMuxStream
	used    int64 // guarded by the pool
}

// place is a stream with room for one more wait, taken.
func (p *waitPool) place(ctx context.Context) (*pooledStream, error) {
	select {
	case p.opening <- struct{}{}:
		defer func() { <-p.opening }()
	case <-ctx.Done():
		return nil, ctx.Err()
	}
	if got := p.room(); got != nil || ctx.Err() != nil {
		return got, ctx.Err()
	}
	b := &Binding{Project: p.project, Gateway: p.door}
	if err := b.enableWaitMux(p.project, WaitMuxHeldFeature); err != nil {
		return nil, err
	}
	b.waitMux.isCarrier = true
	stream, legacy, _, err := b.waitMux.acquire(p.ctx)
	if legacy != nil {
		legacy.close()
		err = errNoHeldWaits
	}
	if err != nil {
		b.CloseWaitMux()
		return nil, err
	}
	s := &pooledStream{binding: b, stream: stream, used: 1}
	p.mu.Lock()
	p.streams[s] = true
	p.mu.Unlock()
	return s, nil
}

func (p *waitPool) room() *pooledStream {
	p.mu.Lock()
	defer p.mu.Unlock()
	for s := range p.streams {
		select {
		case <-s.stream.done:
			delete(p.streams, s)
			s.binding.CloseWaitMux()
			continue
		default:
		}
		if s.used < s.stream.maxJobs {
			s.used++
			return s
		}
	}
	return nil
}

// wait is fabd's answer once job leaves the revision seen, ends, or the wait's timeout passes.
func (p *waitPool) wait(ctx context.Context, job string, seen any) (map[string]any, error) {
	return p.held(ctx, proto.Request{Op: "job.wait", Fields: map[string]any{
		"project": p.project, "job": job, "seen_revision": seen, "timeout_ms": waitTimeoutMS}})
}

// held is fabd's answer to one read that it holds on a stream.
func (p *waitPool) held(ctx context.Context, request proto.Request) (map[string]any, error) {
	s, err := p.place(ctx)
	if err != nil {
		return nil, err
	}
	defer func() {
		p.mu.Lock()
		s.used--
		p.mu.Unlock()
	}()
	return s.stream.wait(ctx, request)
}

func (p *waitPool) close() {
	p.mu.Lock()
	defer p.mu.Unlock()
	for s := range p.streams {
		s.binding.CloseWaitMux()
	}
}

type carrier struct {
	ctx     context.Context
	project string
	ask     func(ctx context.Context, job string, seen any) (map[string]any, error)
	log     func(ctx context.Context, request proto.Request) (map[string]any, error)

	mu     sync.Mutex
	conns  map[*carrierConn]bool
	jobs   map[string]*carriedJob
	left   time.Time // when the last follower left
	sole   time.Time // until then every follower is told to go itself (errNoHeldWaits)
	closed bool
}

type carrierConn struct {
	conn  net.Conn
	write sync.Mutex
	open  bool // its stream is open, so a cut drops it; guarded by carrier.mu
}

// carriedJob is one job somebody follows: one wait at fabd, whoever follows it here.
type carriedJob struct {
	name  string
	waits map[*carrierWait]bool
	last  map[string]any // fabd's last answer, nil before the first
	end   context.CancelFunc
}

type carrierWait struct {
	on   *carrierConn
	id   any
	seen any // nil: answered with whatever fabd has
}

func (f *carrierConn) send(doc map[string]any) {
	f.write.Lock()
	defer f.write.Unlock()
	f.conn.SetWriteDeadline(time.Now().Add(cutSendRead))
	if proto.WriteFrame(f.conn, doc) != nil {
		f.conn.Close()
	}
}

// over says whether nobody has followed anything for idle, and from then on takes nobody.
func (c *carrier) over(idle time.Duration) bool {
	c.mu.Lock()
	defer c.mu.Unlock()
	c.closed = len(c.conns) == 0 && time.Since(c.left) >= idle
	return c.closed
}

// serve is one follower's stream: hello, the opener, then its waits and cancels until it leaves.
func (c *carrier) serve(conn net.Conn) {
	defer conn.Close()
	greet := deadlineConn{Conn: conn, timeout: carrierSays}
	hello, err := readDoc(greet)
	if err != nil || hello["op"] != "hello" {
		return
	}
	f := &carrierConn{conn: conn}
	c.mu.Lock()
	if c.closed {
		c.mu.Unlock()
		return
	}
	c.conns[f] = true
	features := []string{WaitMuxFeature, WaitMuxFollowFeature, LogWaitFeature}
	if time.Now().Before(c.sole) {
		features = []string{}
	}
	c.mu.Unlock()
	defer c.leave(f)
	if proto.WriteFrame(greet, map[string]any{"ok": true, "features": features}) != nil {
		return
	}
	open, err := readDoc(greet)
	if err != nil {
		return
	}
	if open["op"] != waitMuxOp || Str(open["project"]) != c.project {
		f.send(map[string]any{"ok": false, "error": "DENIED", "detail": "this carrier waits for project " + c.project})
		return
	}
	f.send(map[string]any{"ok": true, "max_jobs": carrierJobs})
	conn.SetDeadline(time.Time{})
	c.mu.Lock()
	f.open = true
	c.mu.Unlock()
	ctx, end := context.WithCancel(c.ctx)
	defer end()
	type read struct {
		ctx context.Context
		end context.CancelFunc
	}
	logs := map[int64]read{}
	for {
		frame, err := readDoc(conn)
		if err != nil {
			return
		}
		id, ok := positiveWireInt(frame["id"])
		if !ok {
			return
		}
		switch frame["op"] {
		case "wait":
			w := &carrierWait{on: f, id: id, seen: frame["seen_revision"]}
			job := c.take(Str(frame["job"]), w)
			if job == nil {
				return
			}
			timeout := time.Duration(min(max(NumInt(frame["timeout_ms"]), 0), waitTimeoutMS)) * time.Millisecond
			time.AfterFunc(timeout, func() { c.tell(job, func(one *carrierWait) bool { return one == w }) })
		case "log":
			maps.DeleteFunc(logs, func(_ int64, r read) bool { return r.ctx.Err() != nil })
			var r read
			r.ctx, r.end = context.WithCancel(ctx)
			logs[id] = r
			go func() {
				defer r.end()
				c.readLog(r.ctx, f, id, frame)
			}()
		case "cancel":
			if r, ok := logs[id]; ok {
				r.end()
				continue
			}
			c.drop(func(w *carrierWait) bool { return w.on == f && w.id == any(id) })
		default:
			return
		}
	}
}

// readLog passes one held log read on to fabd and its answer back. A fabd that gives none costs this follower its stream,
// so that it decides itself how long to ask again, from the byte it holds.
func (c *carrier) readLog(ctx context.Context, f *carrierConn, id int64, frame map[string]any) {
	fields := map[string]any{"project": c.project}
	for _, k := range logWaitFields {
		if v, ok := frame[k]; ok && k != "project" {
			fields[k] = v
		}
	}
	reply, err := c.log(ctx, proto.Request{Op: "job.log", Fields: fields})
	var full waitMuxAnswer
	var refused *Refused
	if errors.As(err, &full) {
		refused = full.Refused
	} else if errors.Is(err, errNoLogWait) || errors.Is(err, errNoHeldWaits) {
		refused = &Refused{Code: codeNoLogWait, Detail: err.Error()}
	} else {
		errors.As(err, &refused)
	}
	switch {
	case ctx.Err() != nil:
		return
	case refused != nil:
		reply = map[string]any{"ok": false, "error": refused.Code, "detail": refused.Detail}
	case err != nil:
		f.conn.Close()
		return
	}
	reply["id"] = id
	f.send(reply)
}

func (c *carrier) leave(f *carrierConn) {
	c.drop(func(w *carrierWait) bool { return w.on == f })
	c.mu.Lock()
	defer c.mu.Unlock()
	delete(c.conns, f)
	c.left = time.Now()
}

func (c *carrier) drop(gone func(*carrierWait) bool) {
	c.mu.Lock()
	defer c.mu.Unlock()
	for _, job := range c.jobs {
		for w := range job.waits {
			if gone(w) {
				delete(job.waits, w)
				c.rest(job)
			}
		}
	}
}

// rest lets a job go once nobody has waited for it for carrierRest: fabd ends an attached job nobody waits on, so a wait
// kept here for a lost client would keep its job alive.
func (c *carrier) rest(job *carriedJob) {
	if len(job.waits) == 0 {
		time.AfterFunc(carrierRest, func() {
			c.mu.Lock()
			defer c.mu.Unlock()
			if len(job.waits) == 0 {
				c.forget(job)
			}
		})
	}
}

func (c *carrier) forget(job *carriedJob) {
	job.end()
	if c.jobs[job.name] == job {
		delete(c.jobs, job.name)
	}
}

// take holds w for its job, which is followed at fabd from its first wait on; nil once the carrier is cut.
func (c *carrier) take(name string, w *carrierWait) *carriedJob {
	c.mu.Lock()
	if !c.conns[w.on] {
		c.mu.Unlock()
		return nil
	}
	job := c.jobs[name]
	if job == nil {
		ctx, end := context.WithCancel(c.ctx)
		job = &carriedJob{name: name, waits: map[*carrierWait]bool{}, end: end}
		c.jobs[name] = job
		go c.follow(ctx, job)
	}
	job.waits[w] = true
	c.mu.Unlock()
	c.tell(job, nil)
	return job
}

// tell answers, from fabd's last word on the job, the waits it is news to and those also names.
func (c *carrier) tell(job *carriedJob, also func(*carrierWait) bool) {
	c.mu.Lock()
	if job.last == nil {
		c.mu.Unlock()
		return // fabd's first answer goes to everyone
	}
	doc, _ := job.last["job"].(map[string]any)
	var due []*carrierWait
	for w := range job.waits {
		if w.seen == nil || PyStr(doc["revision"]) != PyStr(w.seen) || Truthy(doc["terminal"]) || also != nil && also(w) {
			due = append(due, w)
			delete(job.waits, w)
		}
	}
	reply := job.last
	if len(due) > 0 {
		c.rest(job)
	}
	c.mu.Unlock()
	for _, w := range due {
		out := maps.Clone(reply)
		out["id"] = w.id
		w.on.send(out)
	}
}

// follow holds one wait at fabd for job until it ends or nobody follows it.
func (c *carrier) follow(ctx context.Context, job *carriedJob) {
	var seen any
	for {
		reply, err := c.ask(ctx, job.name, seen)
		if ctx.Err() != nil {
			return
		}
		doc, _ := reply["job"].(map[string]any)
		var refused *Refused
		var full waitMuxAnswer
		if errors.As(err, &full) {
			refused = full.Refused
		} else {
			errors.As(err, &refused)
		}
		switch {
		case refused != nil:
			c.mu.Lock()
			waits := job.waits
			job.waits = map[*carrierWait]bool{}
			c.forget(job)
			c.mu.Unlock()
			for w := range waits {
				w.on.send(map[string]any{"id": w.id, "ok": false, "error": refused.Code, "detail": refused.Detail})
			}
			return
		case err != nil || doc["revision"] == nil:
			c.cut(errors.Is(err, errNoHeldWaits))
			return
		}
		c.mu.Lock()
		job.last = reply
		over := Truthy(doc["terminal"])
		if over {
			c.forget(job) // a later follow of it asks fabd afresh
		}
		c.mu.Unlock()
		c.tell(job, nil)
		if over {
			return
		}
		seen = doc["revision"]
	}
}

// cut drops every follower with an open stream, who then decides for itself how long to ask again: fabd gave no answer, or
// (sole) cannot hold waits side by side. One still opening has asked nothing and stays: dropped there, it would pass the
// carrier by for a channel of its own.
func (c *carrier) cut(sole bool) {
	c.mu.Lock()
	var conns []*carrierConn
	for f := range c.conns {
		if f.open {
			delete(c.conns, f)
			conns = append(conns, f)
		}
	}
	c.left = time.Now()
	for _, job := range c.jobs {
		job.waits = map[*carrierWait]bool{}
		c.forget(job)
	}
	if sole {
		c.sole = time.Now().Add(carrierSole)
	}
	c.mu.Unlock()
	for _, f := range conns {
		f.conn.Close()
	}
}
