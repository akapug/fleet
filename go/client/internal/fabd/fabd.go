// The client carries no policy: exit codes are the contract — the job's own,
// 94 UNKNOWN (retry with --key), 2 refusal, 130 cancelled, 1 usage.
package fabd

import (
	"bytes"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"math/rand/v2"
	"net"
	"os"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/sock"
)

const (
	ClientName  = "fabc/0.1"
	Proto       = 1
	ExitUnknown = 94
	ExitRefused = 2
	PlacementQuiet = "placement-quiet/1"
	// SpeedFloorSource admits the diagnostic source alongside the existing numeric speed floor.
	SpeedFloorSource = "speed-floor-source/1"
	// WorkKinds is the hello feature of a fabd that takes a submit's placement.work_kind (`--work-kind`, its job.kinds).
	WorkKinds = "work-kinds/1"
	ExpectSpeeds = "expect-speeds/1"
)

const callTimeout = 120 * time.Second

// cutSendRead is client.py's CUT_SEND_READ_S: how long a send fabd cut short waits for the answer fabd wrote before it
// closed (a refusal of a stream it stopped reading).
const cutSendRead = 5 * time.Second

// retryDelays is call_retrying's sleep schedule after the immediate first
// attempt: 0.5, 1, 2, 4, 8 s — six calls total, retries only on Unreachable.
// A var so tests can shrink it.
var retryDelays = []time.Duration{
	500 * time.Millisecond, time.Second, 2 * time.Second, 4 * time.Second, 8 * time.Second,
}

// RetryDelays is that schedule, for a caller that retries a streaming call itself (shipInput's chunks).
func RetryDelays() []time.Duration { return retryDelays }

// SetRetryDelays swaps that schedule for d and returns the restore: a test in another package (cmd/fabc's unreachable
// exit) keeps the same attempts without sleeping the real 15.5 s between them. Production never calls it.
func SetRetryDelays(d []time.Duration) (restore func()) {
	old := retryDelays
	retryDelays = d
	return func() { retryDelays = old }
}

// SetRestartWait swaps the closed-door/drain restart wait and initial redial window for tests in other packages
// (cmd/fabc's unreachable exit) and returns the restore. Production never calls it.
func SetRestartWait(wait, redial time.Duration) (restore func()) {
	oldWait, oldRedial := restartWait, drainRedial
	restartWait = func(*Door) time.Duration { return wait }
	drainRedial = redial
	return func() { restartWait, drainRedial = oldWait, oldRedial }
}

// Refused is a fabd ok:false answer. Code is the machine reason, Detail the
// human tail; Error() is client.py Refused's "%s: %s" shape.
type Refused struct {
	Code   string
	Detail string
	Reply  map[string]any
}

func (e *Refused) Error() string { return e.Code + ": " + e.Detail }

// Unreachable means no answer was observed: the operation's outcome is
// UNKNOWN and the caller retries with the same --key.
// Unsent marks a no-answer from before the request frame went out (fabd's
// hello never came back): only then may the call go down another address.
// Draining marks a stopping fabd's DRAINING refusal of a connection that had sent no request; DrainWait is its wait_s.
// Closed marks a door with nothing behind it: nothing listened at its address (connection refused, or no socket at the
// path), or the door's bridge found no fabd (exit 75). That is a door between two fabds, as a client that dials after the
// stopping one's DRAINING window sees it; nothing was sent, so throughDrain dials again up to client.door_restart_wait_s.
type Unreachable struct {
	Msg       string
	Unsent    bool
	Draining  bool
	DrainWait time.Duration
	Closed    bool
	// SharedEnd marks a channel on a standing shared master that ended before fabd's hello, ssh saying nothing: the
	// door's sshd refused the session (a master at its MaxSessions, sshd.log "no more sessions") or the master's
	// connection dropped. It is Unsent too. A read asks again on a connection of its own (onUsableMaster); a write stays
	// one call and says nothing was sent.
	SharedEnd bool
	// Deadline marks a no-answer the CALLER's own wait cut: the request went out and the callee may still be working
	// on it, so this is not a fabd that went away and its call is not safe to send again (resending).
	Deadline bool
	master   os.FileInfo // that master's socket as the call found it
}

func (e *Unreachable) Error() string { return e.Msg }

// Unchanged is fabd's one answer for a write with nothing to do (unchanged.py): what was asked already holds, so nothing
// was written and nobody was told. Line is that answer word for word; a verb prints it on stdout and exits 0 (SaidUnchanged).
type Unchanged struct{ Line string }

func (e *Unchanged) Error() string { return e.Line }

// SaidUnchanged prints an Unchanged answer and says so: (0, true). Every verb's error path asks it first, so a no-op reads
// the same from each verb and never as a refusal.
func SaidUnchanged(err error) (int, bool) {
	var nothing *Unchanged
	if !errors.As(err, &nothing) {
		return 0, false
	}
	fmt.Println(nothing.Line)
	return 0, true
}

// Binding is client.py's resolved binding. A local Identity proves the key
// over each connection's hello challenge. Token and gateway bindings retain
// their own authentication and send no local proof.
type Binding struct {
	Socket   string
	Token    *string
	Identity string
	Project  string
	Repo     string
	Gateway  *Door
	lead     bool // its follows reconnect in the first slice after a drop (LeadFollows, LeadJob)
	waitMux  *waitMuxBinding
}

// LeadJob is a job whose follow reconnects first after a drop: p0, or land work.
func LeadJob(job map[string]any) bool {
	return Str(job["priority"]) == "p0" || Str(job["kind"]) == "LAND"
}

// errLine is client.py's _err: one "fab: ..." line on stderr.
func errLine(format string, args ...any) {
	fmt.Fprintf(os.Stderr, "fab: "+format+"\n", args...)
}

// deadlineConn mirrors Python's sock.settimeout(timeout): the deadline is
// per socket operation, so every Read and Write gets a fresh budget. An
// absolute SetDeadline would bill a slow trickle against one budget, which
// settimeout never does.
type deadlineConn struct {
	net.Conn
	timeout time.Duration
}

func (c deadlineConn) Read(p []byte) (int, error) {
	c.Conn.SetDeadline(time.Now().Add(c.timeout))
	return c.Conn.Read(p)
}

func (c deadlineConn) Write(p []byte) (int, error) {
	c.Conn.SetDeadline(time.Now().Add(c.timeout))
	return c.Conn.Write(p)
}

// readDoc reads one frame into a map with UseNumber, so integer reply fields
// (offsets, revisions, exit codes, sizes) stay exact the way json.loads
// keeps them. A non-object or trailing-bytes frame is a FrameError-shaped
// failure, matching wire.read_frame's dict check.
func readDoc(r io.Reader) (map[string]any, error) {
	body, err := proto.ReadBody(r)
	if err != nil {
		return nil, err
	}
	dec := json.NewDecoder(bytes.NewReader(body))
	dec.UseNumber()
	var doc map[string]any
	if err := dec.Decode(&doc); err != nil {
		return nil, fmt.Errorf("frame is not JSON (%v)", err)
	}
	if doc == nil {
		return nil, errors.New("frame is not a JSON object")
	}
	var extra any
	if err := dec.Decode(&extra); err != io.EOF {
		return nil, errors.New("frame has trailing bytes")
	}
	return doc, nil
}

func refusedFrom(reply map[string]any) *Refused {
	// client.py's Refused: "%s: %s" % (reply.get("error"), reply.get("detail", ""))
	// — .get() absent reads None ("None"), a present null detail reads
	// "None" too while an absent one reads "".
	code := PyStr(reply["error"])
	detail := ""
	if d, ok := reply["detail"]; ok {
		detail = PyStr(d)
	}
	return &Refused{Code: code, Detail: detail, Reply: reply}
}

func replyOK(reply map[string]any) bool {
	ok, _ := reply["ok"].(bool)
	return ok
}

// unreachable wraps a transport failure the way client.py's call() does:
// "<op>: <cause>", or for a gateway channel "<op>: <what ssh said>".
func unreachable(op string, cause any) *Unreachable {
	return &Unreachable{Msg: fmt.Sprintf("%s: %v", op, cause)}
}

// Call is one connection: hello, then one op. streamPath, when set, sends
// exactly its bytes raw on the same connection after the request frame —
// source.put's bundle, with no frame around it. timeout bounds each socket
// operation (120 s default, as call()'s timeout=120; source.put passes an
// hour). timeout <= 0 takes the default.
func Call(b *Binding, request proto.Request, streamPath string, timeout time.Duration) (map[string]any, error) {
	return resending(request.Op, b.Gateway, func() (map[string]any, error) { return dial(b, request, streamPath, 0, -1, sinkTo{}, timeout) })
}

// CallRange is Call sending only length bytes of streamPath from offset: one chunk of input.put.
func CallRange(b *Binding, request proto.Request, streamPath string, offset, length int64, timeout time.Duration) (map[string]any, error) {
	return resending(request.Op, b.Gateway, func() (map[string]any, error) { return dial(b, request, streamPath, offset, length, sinkTo{}, timeout) })
}

// StreamPart is one byte slice of a file streamed raw after a request frame (client.py's stream_parts).
type StreamPart struct {
	Path   string
	Offset int64
	Length int64 // < 0 streams the whole file
}

// CallParts is Call streaming multiple raw file parts verbatim on one connection (input.blobs).
func CallParts(b *Binding, request proto.Request, parts []StreamPart, timeout time.Duration) (map[string]any, error) {
	return resending(request.Op, b.Gateway, func() (map[string]any, error) {
		return dialContext(context.Background(), b, request, parts, sinkTo{}, timeout)
	})
}

// CallSink reads the raw stream after a successful reply, retaining at most limit bytes
// (zero means unbounded). A one-byte overrun probe never writes the crossing byte.
func CallSink(b *Binding, request proto.Request, sinkPath string, limit int64, timeout time.Duration) (map[string]any, error) {
	return callSinkKept(b, request, sinkTo{path: sinkPath, limit: limit}, timeout)
}

// callSinkKept is CallSink with a first place for a stream of at most keep bytes (sinkTo.first).
func callSinkKept(b *Binding, request proto.Request, to sinkTo, timeout time.Duration) (map[string]any, error) {
	return resending(request.Op, b.Gateway, func() (map[string]any, error) {
		return dial(b, request, "", 0, -1, to, timeout)
	})
}

// SinkFull is a local delivery limit, not a failed connection or a retryable cut.
type SinkFull struct {
	Op    string
	Limit int64
}

func (e *SinkFull) Error() string {
	return fmt.Sprintf("%s: the stream passed %d bytes; the partial file was deleted", e.Op, e.Limit)
}

type sinkTo struct {
	path  string
	limit int64
	// first, when named, takes the stream while it is at most keep bytes (a file in memory); a longer one moves to
	// path, so a stream is on disk only when path then exists.
	first string
	keep  int64
}

// drain copies a streaming op's raw bytes from conn into s.path up to the close, or stops at s.limit, deletes the partial
// file, and returns full=true.
func (s sinkTo) drain(conn io.Reader) (bool, error) {
	from := conn
	if s.limit > 0 {
		from = io.LimitReader(conn, s.limit)
	}
	at := s.path
	if s.first != "" {
		at = s.first
		// A call sent again starts over: what an earlier try moved to disk is not this stream's.
		if err := os.Remove(s.path); err != nil && !errors.Is(err, os.ErrNotExist) {
			return false, err
		}
	}
	out, err := os.Create(at)
	if err != nil {
		return false, err
	}
	var n int64
	if s.first != "" {
		if n, err = io.CopyN(out, from, s.keep); err == nil {
			out, err = moveSink(out, s.path)
			at = s.path
			if err == nil {
				var rest int64
				rest, err = io.Copy(out, from)
				n += rest
			}
		} else if errors.Is(err, io.EOF) {
			err = nil
		}
	} else {
		n, err = io.Copy(out, from)
	}
	if cerr := out.Close(); err == nil {
		err = cerr
	}
	if err == nil && s.limit > 0 && n == s.limit {
		// The bound reached: one byte more is a stream past it, and that byte is never written.
		var one [1]byte
		if k, rerr := io.ReadFull(conn, one[:]); k > 0 {
			if err := os.Remove(at); err != nil {
				return false, err
			}
			return true, nil
		} else if rerr != nil && !errors.Is(rerr, io.EOF) {
			return false, rerr
		}
	}
	return false, err
}

// moveSink carries what out holds to a new file at path and removes out; the file it returns stands at its end.
func moveSink(out *os.File, path string) (*os.File, error) {
	from, err := os.Open(out.Name())
	if err != nil {
		return out, err
	}
	defer from.Close()
	to, err := os.Create(path)
	if err != nil {
		return out, err
	}
	if _, err := io.Copy(to, from); err != nil {
		return to, errors.Join(err, out.Close())
	}
	return to, errors.Join(out.Close(), os.Remove(out.Name()))
}

const codeDraining = "DRAINING"

var drainRedial = 2 * time.Second

var restartWait = func(door *Door) time.Duration { return seconds(doorSetting(door, "door_restart_wait_s")) }

// dial is call, and while fabd is stopping or its door is closed, call again: a DRAINING refusal, a closed door (nothing
// listening there, as between one fabd's exit and the next one's start) and unsent no-answers after DRAINING are dialed
// again, less and less often, until the stopping fabd's wait_s and restartWait have passed from the first (transport.py
// _redialing, which armed on DRAINING alone). No request went out on any of them, so this holds for every op. When a fabd
// answers, one line says so (transport.py _answered_after_drain): the refusal's line is otherwise a follower's last, and a
// follow whose job then ran an hour with no new state read as an hour in this wait.
func dial(b *Binding, request proto.Request, streamPath string, offset, length int64, sink sinkTo, timeout time.Duration) (map[string]any, error) {
	var parts []StreamPart
	if streamPath != "" {
		parts = []StreamPart{{Path: streamPath, Offset: offset, Length: length}}
	}
	return dialContext(context.Background(), b, request, parts, sink, timeout)
}

func dialContext(ctx context.Context, b *Binding, request proto.Request, parts []StreamPart, sink sinkTo, timeout time.Duration) (map[string]any, error) {
	if timeout <= 0 {
		timeout = callTimeout
	}
	once := func() (map[string]any, error) {
		return routeCall(b, request.Op, func(one *Binding) (map[string]any, error) {
			c, err := openCall(ctx, one, request.Op, timeout)
			if err != nil {
				return nil, err
			}
			defer c.close()
			return c.exchange(ctx, one, request, parts, sink, timeout)
		})
	}
	return throughDrain(ctx, b.Gateway, request.Op, func() (map[string]any, error) {
		reply, err := once()
		if err != nil && startedOwnServer(b, err) {
			return once()
		}
		return reply, err
	})
}

func throughDrain[T any](ctx context.Context, door *Door, op string, once func() (T, error)) (T, error) {
	var zero T
	var deadline, began time.Time
	var wait time.Duration
	redial := drainRedial
	closed := false // the wait was armed by a closed door, not a DRAINING refusal
	for {
		if err := ctx.Err(); err != nil {
			return zero, err
		}
		reply, err := once()
		var un *Unreachable
		if err == nil || !errors.As(err, &un) || !un.Unsent || (!un.Draining && !un.Closed && (deadline.IsZero() || closed)) {
			if !began.IsZero() && (err == nil || !errors.As(err, &un)) {
				if closed {
					errLine("a fabd answered %s %d s after its door was found closed", op, int64(time.Since(began)/time.Second))
				} else {
					errLine("the next fabd answered %s %d s after the stopping one refused it", op,
						int64(time.Since(began)/time.Second))
				}
			}
			return reply, err
		}
		now := time.Now()
		if deadline.IsZero() {
			// The first refusal bounds the whole stop; a later one never moves the end, so a fabd that refuses DRAINING past
			// its own bound, or a door that stays closed, is not dialed forever.
			wait = restartWait(door)
			if un.Draining {
				errLine("%s; it was not sent, so it is dialed again until the next fabd answers, up to %d s", un.Msg,
					int64((un.DrainWait+wait)/time.Second))
				deadline = now.Add(un.DrainWait + wait)
			} else {
				if wait <= 0 {
					return reply, err
				}
				closed = true
				errLine("%s; it was not sent, and nothing answers at the door, as while its fabd restarts: dialed again until a "+
					"fabd answers, up to %d s (client.door_restart_wait_s)", un.Msg, int64(wait/time.Second))
				deadline = now.Add(wait)
			}
			began = now
		}
		if !now.Before(deadline) {
			if closed {
				return zero, &Unreachable{Msg: fmt.Sprintf("%s; nothing answered at the door for %d s (client.door_restart_wait_s), "+
					"so no fabd came back there%s", un.Msg, int64(wait/time.Second), neverSent(op)), Unsent: true, Closed: true}
			}
			return zero, &Unreachable{Msg: fmt.Sprintf("%s; fabd was stopping, and no fabd answered by the end of its drain and %d s more%s",
				un.Msg, int64(wait/time.Second), neverSent(op)), Unsent: true}
		}
		// Drawn at random over a window that doubles up to half the wait: every client of one restart starts here at the same
		// moment, and a fixed step brought them all back as one (reconnectDelay).
		if err := followSleep(ctx, min(reconnectDraw(redial), deadline.Sub(now))); err != nil {
			return zero, err
		}
		redial = min(2*redial, max(drainRedial, wait/2))
	}
}

// draining is a DRAINING hello refusal as the no-answer it is: unsent, with the stopping fabd's wait_s.
func draining(op string, refused *Refused) *Unreachable {
	detail := refused.Detail
	if detail == "" {
		detail = "fabd is stopping"
	}
	wait := NumInt(refused.Reply["wait_s"])
	if wait < 0 {
		wait = 0
	}
	return &Unreachable{Msg: fmt.Sprintf("%s: %s", op, detail), Unsent: true, Draining: true, DrainWait: time.Duration(wait) * time.Second}
}

// ResendSafe holds the ops whose second arrival leaves what the first would have (client/PROTOCOL.md, "A call cut
// after its request"), as transport.py RESEND_SAFE: job.artifacts reads, source.put stores a bundle's objects
// under their own ids, and node.gc removes what its policy names garbage when it runs. A call of one that gets no
// answer is sent again on retryDelays; any other op's no answer stays UNKNOWN, sent once.
var ResendSafe = map[string]bool{"job.artifacts": true, "source.put": true, "node.gc": true}

// resending is one call, and for a ResendSafe op that got no answer, the same call again after each of retryDelays. Once
// one of them went out, the no-answer it ends on is afterSent's.
func resending(op string, door *Door, call func() (map[string]any, error)) (map[string]any, error) {
	once := func() (map[string]any, error) { return admitted(op, door, call) }
	reply, err := once()
	if !ResendSafe[op] {
		return reply, err
	}
	var sent *Unreachable
	for i := 0; ; i++ {
		var un *Unreachable
		if !errors.As(err, &un) {
			return reply, err
		}
		if un.Deadline {
			errLine("%s; its own wait ran out, so its work may still be running there: reading that answer again "+
				"would meet it, and the node's answer is its inventory when the pass ends", un.Msg)
			return reply, err
		}
		if op == "node.gc" && !un.Unsent {
			line := fmt.Sprintf("%s; it may have reached a fabd and its pass may still be running there: sending it "+
				"again would meet that pass, and the node's answer is its inventory when the pass ends", un.Msg)
			errLine("%s", line)
			return reply, &Unreachable{Msg: line, Closed: un.Closed}
		}
		if sent != nil {
			un = afterSent(op, sent, un)
			err = un
		} else if !un.Unsent {
			sent = un
		}
		if i == len(retryDelays) || un.Closed && restartWait(door) > 0 { // dial already waited for a closed door
			return reply, err
		}
		wait := retryDelays[i]
		errLine("%s; no answer, and %s is safe to send again: sending it again in %s", un.Msg, op, wait)
		time.Sleep(wait)
		reply, err = once()
	}
}

// neverSent and sharedEndUnsent are the clauses a dial's no-answer carries when its request never went out. afterSent
// cuts them from a later dial's message once an earlier dial of the same call went out.
func neverSent(op string) string { return "; " + op + " was never sent" }

const sharedEndUnsent = "; it ended before fabd's hello, so nothing was sent (a door sshd at MaxSessions refuses a shared connection's new channel so)"

// afterSent is a call's last no-answer when an earlier dial of it went out and got none (sent): whatever the last
// dial says of itself, the call may have reached a fabd, so it is not Unsent and does not say it was never sent.
func afterSent(op string, sent, last *Unreachable) *Unreachable {
	if !last.Unsent {
		return last
	}
	msg := strings.Replace(strings.Replace(last.Msg, neverSent(op), "", 1), sharedEndUnsent, "", 1)
	return &Unreachable{Msg: fmt.Sprintf("%s; an earlier dial sent %s and got no answer (%s), so it may have reached a fabd",
		msg, op, sent.Msg), Closed: last.Closed}
}

// silentMaster is a call's channel on a standing shared master that gave no hello within mux_answer_s: a master whose
// route is gone. No request frame went out, so the call may dial again on a connection of its own for every op.
type silentMaster struct {
	path   string
	master os.FileInfo // its socket as the call found it
	after  int64
}

func (e *silentMaster) Error() string {
	return fmt.Sprintf("a shared ssh master gave no hello in %d s (client.ssh_mux_answer_s)", e.after)
}

// routeCall shares host selection and stale-master recovery between ordinary
// calls and wait-stream negotiation. Only a missed hello can drop a master.
func routeCall[T any](b *Binding, op string, once func(*Binding) (T, error)) (T, error) {
	if b.Gateway != nil && len(b.Gateway.Hosts) > 1 {
		return callHosts(b, func(one *Binding) (T, error) {
			return onUsableMaster(one, op, once)
		})
	}
	return onUsableMaster(b, op, once)
}

// SafeReads are the ops that change nothing at fabd, so asking again is always safe: a read whose channel on a
// shared master ended before fabd's hello (SharedEnd) asks again at once on a connection of its own. Writes stay
// one call.
var SafeReads = map[string]bool{
	"job.get": true, "job.list": true, "job.wait": true, waitMuxOp: true, "job.log": true, "job.top": true,
	"capacity.read": true, "status.read": true, "node.list": true, "node.holds": true, "project.list": true, "whoami": true,
}

func onUsableMaster[T any](b *Binding, op string, once func(*Binding) (T, error)) (T, error) {
	reply, err := once(b)
	var silent *silentMaster
	if !errors.As(err, &silent) {
		var un *Unreachable
		if !errors.As(err, &un) || !un.SharedEnd {
			return reply, err
		}
		// A full master keeps its channels and takes no more calls: the next one makes a fresh master, once. Calls that
		// failed with this one leave that fresh one standing.
		retireMaster(controlPath(b.Gateway), un.master)
		if !SafeReads[op] {
			return reply, err
		}
		errLine("%s; %s is a read, so it asks again on a connection of its own", un.Msg, op)
		door := *b.Gateway
		door.NoMux = true
		fresh := *b
		fresh.Gateway = &door
		return once(&fresh)
	}
	retireMaster(silent.path, silent.master)
	door := *b.Gateway
	door.NoMux = true
	fresh := *b
	fresh.Gateway = &door
	reply, err = once(&fresh)
	var un *Unreachable
	if errors.As(err, &un) {
		// Keep the fresh dial's send and restart state for callHosts and throughDrain.
		un.Msg = fmt.Sprintf("%s; %s, was dropped, and a fresh dial failed too: check the route to the door", un.Msg, silent.Error())
	}
	return reply, err
}

// callConn owns an authenticated channel and the hello exchanged on it.
// The owner must close it, including when negotiation selects legacy wait.
type callConn struct {
	gw   *gateway
	raw  net.Conn
	conn net.Conn
	ack  map[string]any
	stop func() bool
}

func (c *callConn) close() {
	if c.stop != nil {
		c.stop()
	}
	if c.gw != nil {
		c.gw.close()
	} else {
		c.raw.Close()
	}
}

func openCall(ctx context.Context, b *Binding, op string, timeout time.Duration) (*callConn, error) {
	if err := ctx.Err(); err != nil {
		return nil, err
	}
	var gw *gateway
	var raw net.Conn
	// A channel on a master that already stands answers fabd's hello at once; one that does not within mux_answer_s is
	// on a master whose route is gone. A call that makes the master (or shares none) waits its own timeout.
	shared, answerIn := "", time.Duration(0)
	var master os.FileInfo
	if b.Gateway != nil {
		shared = controlPath(b.Gateway)
		if shared != "" {
			if st, err := os.Lstat(shared); err == nil {
				master, answerIn = st, seconds(doorSetting(b.Gateway, "mux_answer_s"))
			}
		}
		if shared == "" || !masterStands(shared) { // this call would start an ssh, and in a systemd scope if it shares
			if listens, known := ownListener(b.Gateway.Host, b.Gateway.Port); known && !listens {
				return nil, &Unreachable{Msg: fmt.Sprintf("%s: ssh: connect to host %s port %s: Connection refused", op,
					b.Gateway.Host, b.Gateway.Port), Unsent: true, Closed: true}
			}
		}
		g, err := newGateway(b.Gateway, shared)
		if err != nil {
			return nil, err // already *Unreachable
		}
		gw = g
		raw = g.conn
	} else {
		d := net.Dialer{Timeout: timeout}
		c, err := sock.DialUnix(ctx, d, b.Socket)
		if err != nil {
			// No connection, no request. Nothing listening at the path, or no socket there, is a closed door: fabd between
			// processes.
			closed := errors.Is(err, syscall.ECONNREFUSED) || errors.Is(err, syscall.ENOENT)
			return nil, &Unreachable{Msg: fmt.Sprintf("connect %s: %v", b.Socket, err), Unsent: true, Closed: closed}
		}
		raw = c
	}
	c := &callConn{gw: gw, raw: raw, conn: deadlineConn{Conn: raw, timeout: timeout}}
	if ctx.Done() != nil {
		c.stop = context.AfterFunc(ctx, func() { raw.Close() })
	}
	opened := false
	defer func() {
		if !opened {
			c.close()
		}
	}()
	greet := c.conn
	if answerIn > 0 && answerIn < timeout {
		greet = deadlineConn{Conn: raw, timeout: answerIn}
	}
	greetErr := func(err error) error {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		if answerIn > 0 && errors.Is(err, os.ErrDeadlineExceeded) {
			gw.cmd.Process.Kill() // close() reaps it
			return &silentMaster{path: shared, master: master, after: int64(answerIn / time.Second)}
		}
		failed := unsent(callFailure(gw, op, err))
		var un *Unreachable
		if errors.As(failed, &un) && gw.doorClosed(un.Msg) {
			un.Closed = true
		} else if un != nil && answerIn > 0 {
			un.SharedEnd, un.master = true, master
			un.Msg += sharedEndUnsent
		}
		return failed
	}

	hello := map[string]any{"op": "hello", "proto": Proto, "client": ClientName}
	if b.Token != nil {
		hello["token"] = *b.Token
	}
	wrote := proto.WriteFrame(greet, hello)
	if wrote != nil && gw != nil {
		return nil, greetErr(wrote)
	}
	// A full fabd refuses and hangs up before it reads: the write then fails, and its answer already waits here.
	ack, err := readDoc(greet)
	if wrote != nil && (err != nil || replyOK(ack)) {
		return nil, greetErr(wrote)
	}
	if err != nil {
		return nil, greetErr(err)
	}
	if !replyOK(ack) {
		refused := refusedFrom(ack)
		if refused.Code == codeDraining {
			return nil, draining(op, refused)
		}
		return nil, refused
	}
	c.ack, opened = ack, true
	return c, nil
}

func (c *callConn) exchange(ctx context.Context, b *Binding, request proto.Request, parts []StreamPart, sink sinkTo, timeout time.Duration) (map[string]any, error) {
	gw, conn, raw, ack := c.gw, c.conn, c.raw, c.ack
	op := request.Op
	failure := func(err error) error {
		if ctx.Err() != nil {
			return ctx.Err()
		}
		return callFailure(gw, op, err)
	}
	request = fitted(request, ack)
	if refused := unserved(request, ack); refused != nil {
		return nil, refused
	}
	var frame any = request
	var err error
	if b.Identity != "" {
		auth, err := prove(b.Identity, ack, timeout)
		if err != nil {
			return nil, err // local authentication failure, never an automatic retry
		}
		frame = provedRequest{Request: request, Auth: auth}
	}
	if err := proto.WriteFrame(conn, frame); err != nil {
		return nil, failure(err)
	}
	var reply map[string]any
	for _, p := range parts {
		if sendErr := streamRaw(conn, p.Path, p.Offset, p.Length); sendErr != nil {
			// fabd may have answered before it read every byte (a refusal) and closed: read that answer first.
			if reply, err = readDoc(deadlineConn{Conn: raw, timeout: cutSendRead}); err != nil {
				return nil, callFailure(gw, op, sendErr)
			}
			break
		}
	}
	if reply == nil {
		if reply, err = readDoc(conn); err != nil {
			return nil, failure(err)
		}
	}
	if !replyOK(reply) {
		return nil, refusedFrom(reply)
	}
	if line, ok := reply["unchanged"].(string); ok && line != "" {
		return nil, &Unchanged{Line: line}
	}
	if sink.path != "" {
		if full, err := sink.drain(conn); full {
			return nil, &SinkFull{Op: op, Limit: sink.limit}
		} else if err != nil {
			var local *os.PathError
			if errors.As(err, &local) && (local.Path == sink.path || sink.first != "" && local.Path == sink.first) {
				return nil, err // Local file errors are not broken channels.
			}
			return nil, failure(err)
		}
		if cut := streamCut(gw, op); cut != nil {
			return nil, cut
		}
	}
	return reply, nil
}

func streamCut(gw *gateway, op string) error {
	if gw == nil || !gw.waitExit(2*time.Second) || gw.exitCode() == 0 {
		return nil
	}
	tail, refused := gw.why()
	if refused != nil {
		return refused
	}
	return unreachable(op, "the stream was cut short: "+tail)
}

// isTimeout is the deadline net gives a socket operation that ran out (deadlineConn's SetDeadline): the caller's own
// wait ended while the callee was still working, which is not the same as a fabd that went away.
func isTimeout(err error) bool {
	var ne net.Error
	return errors.As(err, &ne) && ne.Timeout()
}

// callFailure is call()'s except clause: on a gateway channel ask ssh what
// happened first — a classified refusal, the stderr tail, or nothing when
// ssh is still running — then name the op and the cause.
func callFailure(gw *gateway, op string, err error) error {
	if isTimeout(err) {
		return &Unreachable{Msg: fmt.Sprintf("%s: %v", op, err), Deadline: true}
	}
	if gw != nil {
		if tail, refused := gw.why(); refused != nil {
			return refused
		} else if tail != "" {
			return unreachable(op, tail)
		}
	}
	return unreachable(op, err)
}

// streamRaw sends a file's bytes verbatim — client.py's sock.sendfile: length bytes from offset, or all of it when
// length < 0.
func streamRaw(conn net.Conn, path string, offset, length int64) error {
	f, err := os.Open(path)
	if err != nil {
		return err
	}
	defer f.Close()
	if length < 0 {
		_, err = io.Copy(conn, f)
		return err
	}
	_, err = io.Copy(conn, io.NewSectionReader(f, offset, length))
	return err
}

var fullSleep = func(ctx context.Context, delay time.Duration) error { return followSleep(ctx, delay) }

// admitted is one call, made again while fabd refuses its connection as full (connectionsFull): that refusal comes
// before dispatch, so nothing ran, whatever the op. It is made again client.submit_full_attempts times, each after
// a random part of client.submit_full_backoff_s doubled per try, so the callers of one full moment do not come
// back as one.
func admitted(op string, door *Door, call func() (map[string]any, error)) (map[string]any, error) {
	attempts, backoff := doorSetting(door, "submit_full_attempts"), seconds(doorSetting(door, "submit_full_backoff_s"))
	for tried := int64(0); ; tried++ {
		reply, err := call()
		full := connectionsFull(err)
		if full == nil || tried >= attempts || backoff <= 0 {
			return reply, err
		}
		wait := reconnectDraw(backoff << tried)
		errLine("fabd refused the connection as full (%s); asking %s again in %.1f s, %d of %d (client.submit_full_attempts)",
			full.Detail, op, wait.Seconds(), tried+1, attempts)
		if err := fullSleep(context.Background(), wait); err != nil {
			return reply, err
		}
	}
}

// CallRetrying is client.py's call_retrying: it retries on no-answer, and on fabd refusing the connection as full
// (connectionsFull), which comes before dispatch, so nothing was admitted; the request, key included, never
// changes, so a retry admits it once. The full retries back off from client.submit_full_backoff_s, doubling,
// client.submit_full_attempts times; past them the refusal stands when no dial of the call went out. Once one went
// out and got no answer (sent), the refusals running out say nothing of it: the call may have reached a fabd, so
// it ends UNKNOWN (afterSent), never a plain full refusal a caller reads as not admitted and submits again.
func CallRetrying(b *Binding, request proto.Request, sayKey string) (map[string]any, error) {
	return CallRetryingContext(context.Background(), b, request, sayKey)
}

func CallRetryingContext(ctx context.Context, b *Binding, request proto.Request, sayKey string) (map[string]any, error) {
	attempts, backoff := doorSetting(b.Gateway, "submit_full_attempts"), doorSetting(b.Gateway, "submit_full_backoff_s")
	var sent *Unreachable // a dial of an earlier attempt that went out: a full refusal after it does not unsend it
	wasFull := false
	for tried := int64(0); ; tried++ {
		reply, err := callAnsweredSince(ctx, b, request, sayKey, &sent)
		full := connectionsFull(err)
		if full == nil {
			// A drop after a full refusal is the same busy fabd: one more try of the same request and key, not the end.
			var un *Unreachable
			if !wasFull || tried >= attempts || !errors.As(err, &un) || un.Closed || sayKey == "" && !un.Unsent {
				return reply, err
			}
			delay := seconds(backoff) << tried
			errLine("%s; fabd refused the connection as full before that, so the same request is asked again in %g s, %d of %d (client.submit_full_attempts)",
				un.Msg, delay.Seconds(), tried+1, attempts)
			if err := fullSleep(ctx, delay); err != nil {
				return nil, err
			}
			continue
		}
		wasFull = true
		if tried >= attempts {
			if sent == nil {
				return reply, err
			}
			un := afterSent(request.Op, sent, &Unreachable{Msg: fmt.Sprintf("fabd refused the connection as full (%s) %d times (client.submit_full_attempts)",
				full.Detail, tried+1), Unsent: true})
			return nil, &Unreachable{Msg: outcomeUnknown(un.Msg, sayKey)}
		}
		delay := seconds(backoff) << tried
		errLine("fabd refused the connection as full (%s); asking again in %g s, %d of %d (client.submit_full_attempts)",
			full.Detail, delay.Seconds(), tried+1, attempts)
		if err := fullSleep(ctx, delay); err != nil {
			return nil, err
		}
	}
}

// callAnswered is one call, repeated only on no answer (retryDelays); the request, key included, never changes. sayKey
// appends the UNKNOWN retry hint, exactly as client.py does.
func callAnswered(b *Binding, request proto.Request, sayKey string) (map[string]any, error) {
	var sent *Unreachable
	return callAnsweredSince(context.Background(), b, request, sayKey, &sent)
}

// callAnsweredSince is callAnswered remembering, in *sent, the first dial that went out, across CallRetrying's attempts.
func callAnsweredSince(ctx context.Context, b *Binding, request proto.Request, sayKey string, sent **Unreachable) (map[string]any, error) {
	var last *Unreachable
	for i := 0; i <= len(retryDelays); i++ {
		if i > 0 {
			if err := followSleep(ctx, retryDelays[i-1]); err != nil {
				return nil, err // the caller's limit came first: no more dials
			}
		}
		reply, err := dialContext(ctx, b, request, nil, sinkTo{}, callTimeout)
		if err == nil {
			return reply, nil
		}
		var un *Unreachable
		if !errors.As(err, &un) {
			return nil, err // a Refused is an answer; it is never retried
		}
		if *sent != nil {
			un = afterSent(request.Op, *sent, un)
		} else if !un.Unsent {
			*sent = un
		}
		last = un
		if un.Closed && restartWait(b.Gateway) > 0 {
			break // dial already waited client.door_restart_wait_s for a fabd behind the door
		}
	}
	return nil, &Unreachable{Msg: outcomeUnknown(last.Error(), sayKey), Closed: last.Closed}
}

// outcomeUnknown appends sayKey's UNKNOWN retry hint, exactly as client.py does; no key, no hint.
func outcomeUnknown(msg, sayKey string) string {
	if sayKey != "" {
		msg += "; outcome UNKNOWN, retry with --key " + sayKey
	}
	return msg
}

// FollowPatience is client.py's follow_patience: how long a read of an admitted job keeps asking through no answer.
// FABD_FOLLOW_PATIENCE_S (whole seconds, for a caller with a budget of its own) wins, then the door's follow_patience_s,
// then the shipped client.follow_patience_s. 0 is no limit.
func FollowPatience(b *Binding) int64 {
	if raw, ok := os.LookupEnv(PatienceEnv); ok {
		if value, err := strconv.ParseUint(raw, 10, 63); err == nil {
			return int64(value)
		}
		errLine("%s='%s' is not whole seconds; %s stands", PatienceEnv, raw, PatienceKey)
	}
	return doorSetting(b.Gateway, "follow_patience_s")
}

// connectionsFull recognizes connection admission before dispatch, globally or per principal.
// A follow may retry these safe reads within its patience; other refusals and submits stay answers.
func connectionsFull(err error) *Refused {
	var refused *Refused
	if errors.As(err, &refused) && refused.Code == "BACKPRESSURE" &&
		(refused.Detail == "stream.max_connections" || strings.HasPrefix(refused.Detail, "stream.max_connections_per_principal: ")) {
		return refused
	}
	return nil
}

// CallFollowing is client.py's call_following: a read of a job fabd already admitted (job.wait, job.get), repeated on
// no answer for the patience window. A read is always safe to repeat, and the job runs on its node whether or not this
// client hears fabd; CallRetrying's ~15 s is a submit's budget. fabd refusing the connection as full (connectionsFull)
// is no answer too. One stderr line when an outage starts and one when fabd
// answers again; past the window it is Unreachable naming the read that follows the job again. A call that answers
// costs nothing here.
func CallFollowing(b *Binding, request proto.Request) (map[string]any, error) {
	return CallFollowingContext(context.Background(), b, request)
}

// CallFollowingContext is CallFollowing with a caller-controlled lifetime.
// Canceling releases only this read; it never cancels the Fab job.
func CallFollowingContext(ctx context.Context, b *Binding, request proto.Request) (map[string]any, error) {
	if scope := b.waitMux; scope != nil && (request.Op == "job.wait" || request.Op == "job.log" && request.Fields["wait_ms"] != nil) {
		return scope.follow(ctx, request, b.lead)
	}
	once := func(ctx context.Context, _ func()) (map[string]any, error) {
		return dialContext(ctx, b, request, nil, sinkTo{}, callTimeout)
	}
	return followAnswered(ctx, b, b.lead, request, once)
}

// reconnectDraw is a wait drawn at random from [0, window): a var so a test can take it out of the clock.
var reconnectDraw = func(window time.Duration) time.Duration { return rand.N(window) }

// SetReconnectDraw swaps reconnectDraw for draw and returns the restore, for a test in another package. Production never
// calls it.
func SetReconnectDraw(draw func(window time.Duration) time.Duration) (restore func()) {
	old := reconnectDraw
	reconnectDraw = draw
	return func() { reconnectDraw = old }
}

// reconnectDelay is how long a follow whose read got no answer waits before it reads again, misses reads into the
// outage. So the wait is drawn over the whole of a window (full jitter): client.follow_reconnect_window_ms for the
// first, doubled for each later miss up to client.follow_reconnect_cap_ms. A lead follow (p0 or land work) draws
// its first over client.follow_reconnect_lead_ms instead, the first slice, and doubles from there.
func reconnectDelay(door *Door, lead bool, misses int) time.Duration {
	window := doorSetting(door, "follow_reconnect_window_ms")
	if lead {
		window = min(window, doorSetting(door, "follow_reconnect_lead_ms"))
	}
	ceiling := max(window, doorSetting(door, "follow_reconnect_cap_ms"))
	for ; misses > 0 && window < ceiling; misses-- {
		window *= 2
	}
	return reconnectDraw(time.Duration(max(1, min(window, ceiling))) * time.Millisecond)
}

// followAnswered repeats once until it is answered. once calls reached when fabd is back on its channel: a job.wait then
// holds its answer up to wait.max_ms more, which is no outage.
func followAnswered(ctx context.Context, b *Binding, lead bool, request proto.Request, once func(ctx context.Context, reached func()) (map[string]any, error)) (map[string]any, error) {
	patience := FollowPatience(b)
	job := PyStr(request.Fields["job"])
	var began time.Time
	misses, said := 0, false
	reached := func() {
		if !began.IsZero() && !said {
			said = true
			errLine("fabd answers again after %d s; following job %s", int64(time.Since(began)/time.Second), job)
		}
	}
	for {
		if err := ctx.Err(); err != nil {
			return nil, err
		}
		reply, err := once(ctx, reached)
		if ctx.Err() != nil {
			return nil, ctx.Err()
		}
		if err == nil {
			reached()
			return reply, nil
		}
		var answer waitMuxAnswer
		if errors.As(err, &answer) {
			if connectionsFull(answer.Refused) == nil {
				return nil, answer.Refused // a stream's refusal is fabd's answer, never a no-answer to dial through
			}
			err = answer.Refused // fabd full at the opener or a member wait: admitted nothing, so no answer, as below
		}
		var un *Unreachable
		if full := connectionsFull(err); full != nil {
			un = &Unreachable{Msg: fmt.Sprintf("%s: %s", request.Op, full.Error())}
		} else if !errors.As(err, &un) {
			return nil, err // a Refused is an answer
		}
		now := time.Now()
		if began.IsZero() {
			began = now
			limit := "with no limit"
			if patience > 0 {
				limit = fmt.Sprintf("up to %d s (%s)", patience, PatienceKey)
			}
			errLine("fabd unreachable (%s); job %s keeps running; still following, %s", un.Msg, job, limit)
		} else if patience > 0 && now.Sub(began) >= seconds(patience) {
			return nil, &Unreachable{Msg: fmt.Sprintf("%s; no answer for %d s (%s %d); job %s may still run, and `fab job wait %s`"+
				" follows it again", un.Msg, int64(now.Sub(began)/time.Second), PatienceKey, patience, job, job)}
		}
		delay := reconnectDelay(b.Gateway, lead, misses)
		if patience > 0 {
			delay = min(delay, max(0, began.Add(seconds(patience)).Sub(now)))
		}
		misses++
		if err := followSleep(ctx, delay); err != nil {
			return nil, err
		}
	}
}

func followSleep(ctx context.Context, delay time.Duration) error {
	timer := time.NewTimer(delay)
	defer timer.Stop()
	select {
	case <-ctx.Done():
		return ctx.Err()
	case <-timer.C:
		return nil
	}
}

// NumInt reads a reply's integer field whether the decoder kept it a
// json.Number or it arrived another way; missing reads as 0.
func NumInt(v any) int64 {
	n, _ := NumIntOK(v)
	return n
}

// NumIntOK is NumInt with presence: ok=false when the field is absent or
// not a number, for fields like exit_code where absent and 0 differ.
func NumIntOK(v any) (int64, bool) {
	switch n := v.(type) {
	case json.Number:
		if i, err := n.Int64(); err == nil {
			return i, true
		}
		if f, err := n.Float64(); err == nil {
			return int64(f), true
		}
	case float64:
		return int64(n), true
	case int:
		return int64(n), true
	case int64:
		return n, true
	}
	return 0, false
}

// Names reads a list of names whatever the decoder kept it as: []string (the go client's own exclude_hosts), []any (a
// JSON reply) or one string. An empty or absent field reads as an empty list, never a nil the caller must test.
func Names(v any) []string {
	out := []string{}
	switch list := v.(type) {
	case []string:
		out = append(out, list...)
	case []any:
		for _, item := range list {
			if name := Str(item); name != "" {
				out = append(out, name)
			}
		}
	case string:
		if list != "" {
			out = append(out, list)
		}
	}
	return out
}

// Str reads a reply's string field; absent reads as "".
func Str(v any) string {
	if s, ok := v.(string); ok {
		return s
	}
	return ""
}

// PyStr is Python's str() for the say-lines: None prints "None", numbers
// print plainly. Only used where client.py interpolates a maybe-absent
// reply field into a progress line.
func PyStr(v any) string {
	switch t := v.(type) {
	case nil:
		return "None"
	case string:
		return t
	case json.Number:
		return t.String()
	case bool:
		if t {
			return "True"
		}
		return "False"
	}
	return fmt.Sprint(v)
}

// Truthy is Python truthiness over decoded JSON values — for the
// `if reply["replayed"]`, `job["terminal"]` and `job.get("phase")` checks
// client.py makes on reply fields.
func Truthy(v any) bool {
	switch t := v.(type) {
	case nil:
		return false
	case bool:
		return t
	case string:
		return t != ""
	case json.Number:
		f, err := t.Float64()
		return err == nil && f != 0
	case float64:
		return t != 0
	case int:
		return t != 0
	case int64:
		return t != 0
	case []any:
		return len(t) > 0
	case map[string]any:
		return len(t) > 0
	}
	return true
}

func fitted(request proto.Request, ack map[string]any) proto.Request {
	named := map[string]bool{}
	if features, ok := ack["features"].([]any); ok {
		for _, feature := range features {
			if s, ok := feature.(string); ok {
				named[s] = true
			}
		}
	}
	request = without(request, "placement", "quiet", named[PlacementQuiet])
	request = without(request, "placement", "min_core_speed_source", named[SpeedFloorSource])
	request = without(request, "placement", "work_kind", named[WorkKinds])
	return without(request, "expect", "speeds_milli", named[ExpectSpeeds])
}

// without is request with field's member key left out, unless kept or the request does not ask it; a copy, never the
// caller's maps.
func without(request proto.Request, field, key string, kept bool) proto.Request {
	inner, ok := request.Fields[field].(map[string]any)
	if !ok || kept {
		return request
	}
	if _, asked := inner[key]; !asked {
		return request
	}
	fields := maps.Clone(request.Fields)
	rest := maps.Clone(inner)
	delete(rest, key)
	fields[field] = rest
	request.Fields = fields
	return request
}
