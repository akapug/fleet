// Package fabd is the compiled fabd client transport and the job verbs'
// shared machinery — a port of fabd/client.py's socket half onto the same
// wire client/PROTOCOL.md fixes (uint32 BE length + UTF-8 JSON, one
// connection per call: hello, then one op). fabd's replies are FLAT
// {"ok":true, ...fields...}, not fleetd's {"ok":true,"data":{...}}.
//
// The client carries no policy: exit codes are the contract — the job's own,
// 94 UNKNOWN (retry with --key), 2 refusal, 130 cancelled, 1 usage.
package fabd

import (
	"bytes"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// ClientName is the hello.client string; PROTO matches fabd/__init__.py.
const (
	ClientName  = "fabc/0.1"
	Proto       = 1
	ExitUnknown = 94
	ExitRefused = 2
	// PlacementQuiet is the hello feature of a fabd that takes a submit's placement.quiet (`--quiet-node`):
	// fabd/__init__.py PLACEMENT_QUIET. fitted sends the field only to a fabd naming it.
	PlacementQuiet = "placement-quiet/1"
	// ExpectSpeeds is the hello feature of a fabd that takes a submit's expect.speeds_milli (FAB_EXPECT_SPEEDS):
	// fabd/__init__.py EXPECT_SPEEDS. fitted sends the speeds only to a fabd naming it.
	ExpectSpeeds = "expect-speeds/1"
)

// callTimeout is fabd/client.py's call() default: 120 s per socket
// operation, not per call — see deadlineConn.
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
type Unreachable struct {
	Msg       string
	Unsent    bool
	Draining  bool
	DrainWait time.Duration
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
	var hdr [4]byte
	if _, err := io.ReadFull(r, hdr[:]); err != nil {
		return nil, err
	}
	n := binary.BigEndian.Uint32(hdr[:])
	if n == 0 || n > proto.MaxFrameBytes {
		return nil, fmt.Errorf("bad frame length %d", n)
	}
	body := make([]byte, n)
	if _, err := io.ReadFull(r, body); err != nil {
		return nil, err
	}
	dec := json.NewDecoder(bytes.NewReader(body))
	dec.UseNumber()
	var doc map[string]any
	if err := dec.Decode(&doc); err != nil {
		return nil, fmt.Errorf("frame is not JSON (%v)", err)
	}
	if dec.More() {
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
	return resending(request.Op, func() (map[string]any, error) { return dial(b, request, streamPath, 0, -1, "", timeout) })
}

// CallRange is Call sending only length bytes of streamPath from offset: one chunk of input.put.
func CallRange(b *Binding, request proto.Request, streamPath string, offset, length int64, timeout time.Duration) (map[string]any, error) {
	return resending(request.Op, func() (map[string]any, error) { return dial(b, request, streamPath, offset, length, "", timeout) })
}

// CallSink is Call for an op that answers a reply frame and then raw bytes until close: they go to sinkPath.
func CallSink(b *Binding, request proto.Request, sinkPath string, timeout time.Duration) (map[string]any, error) {
	return resending(request.Op, func() (map[string]any, error) { return dial(b, request, "", 0, -1, sinkPath, timeout) })
}

// codeDraining is a stopping fabd's refusal of a connection that has sent no request (fabd/server.py DRAINING,
// transport.py DRAINING). Nothing was asked, so every op dials again: through the stop (the refusal's wait_s) and then the
// next fabd's start, drainStart more. On 11-14 the next fabd answered 0.8 to 17.2 s after each stop. drainRedial is the
// longest wait between those dials. Vars so tests can shrink them.
const codeDraining = "DRAINING"

var (
	drainStart  = 20 * time.Second
	drainRedial = 2 * time.Second
)

// dial is call, and while fabd is stopping, call again: a DRAINING refusal and every unsent no-answer after it (the
// stopped fabd gone, the next not yet up) is dialed again, up to drainRedial apart, until the stopping fabd's wait_s and
// drainStart have passed from the first refusal (transport.py _redialing). No request went out on any of them, so this
// holds for every op. When the next fabd answers, one line says so (transport.py _answered_after_drain): the refusal's line
// is otherwise a follower's last, and a follow whose job then ran an hour with no new state read as an hour in this wait.
func dial(b *Binding, request proto.Request, streamPath string, offset, length int64, sinkPath string, timeout time.Duration) (map[string]any, error) {
	var deadline, began time.Time
	for {
		reply, err := call(b, request, streamPath, offset, length, sinkPath, timeout)
		var un *Unreachable
		if err == nil || !errors.As(err, &un) || !un.Unsent || (!un.Draining && deadline.IsZero()) {
			if !began.IsZero() && (err == nil || !errors.As(err, &un)) {
				errLine("the next fabd answered %s %d s after the stopping one refused it", request.Op,
					int64(time.Since(began)/time.Second))
			}
			return reply, err
		}
		now := time.Now()
		if un.Draining && deadline.IsZero() {
			// The first refusal's wait_s bounds the whole stop; a later one never moves the end, so a fabd that refuses
			// DRAINING past its own bound is not dialed forever.
			errLine("%s; it was not sent, so it is dialed again until the next fabd answers, up to %d s", un.Msg,
				int64((un.DrainWait+drainStart)/time.Second))
			deadline, began = now.Add(un.DrainWait+drainStart), now
		}
		if !now.Before(deadline) {
			return nil, &Unreachable{Msg: fmt.Sprintf("%s; fabd was stopping, and no fabd answered by the end of its drain and %d s more; %s was never sent",
				un.Msg, int64(drainStart/time.Second), request.Op), Unsent: true}
		}
		time.Sleep(min(drainRedial, deadline.Sub(now)))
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

// ResendSafe holds the ops whose second arrival leaves what the first would have (client/PROTOCOL.md, "A call cut after
// its request"), as transport.py RESEND_SAFE: job.artifacts reads, source.put stores a bundle's objects under their own ids,
// and node.gc removes what its policy names garbage when it runs. A call of one that gets no answer is sent again on
// retryDelays; any other op's no answer stays UNKNOWN, sent once. 11-14: every restart of the door's fabd (7 that night,
// the next fabd answering 0.8 to 17.2 s after the stop) cut `fab gc`, `fab land`'s source.put and artifact deliveries.
var ResendSafe = map[string]bool{"job.artifacts": true, "source.put": true, "node.gc": true}

// resending is one call, and for a ResendSafe op that got no answer, the same call again after each of retryDelays.
func resending(op string, once func() (map[string]any, error)) (map[string]any, error) {
	reply, err := once()
	if !ResendSafe[op] {
		return reply, err
	}
	for _, wait := range retryDelays {
		var un *Unreachable
		if !errors.As(err, &un) {
			return reply, err
		}
		errLine("%s; no answer, and %s is safe to send again: sending it again in %s", un.Msg, op, wait)
		time.Sleep(wait)
		reply, err = once()
	}
	return reply, err
}

// silentMaster is a call's channel on a standing shared master that gave no hello within mux_answer_s: a master whose
// route is gone. No request frame went out, so the call may dial again on a connection of its own for every op.
type silentMaster struct {
	path  string
	after int64
}

func (e *silentMaster) Error() string {
	return fmt.Sprintf("a shared ssh master gave no hello in %d s (client.ssh_mux_answer_s)", e.after)
}

// call is transport.py's call(): one connection, and when its channel rode a silent shared master, that master ended
// (ssh -O exit) and one more dial on a connection of its own. Worst case on a dead route: mux_answer_s for the hello,
// dropMasterWait for the exit, then the fresh dial's ConnectTimeout before ssh says why.
func call(b *Binding, request proto.Request, streamPath string, offset, length int64, sinkPath string, timeout time.Duration) (map[string]any, error) {
	reply, err := callOnce(b, request, streamPath, offset, length, sinkPath, timeout)
	var silent *silentMaster
	if !errors.As(err, &silent) {
		return reply, err
	}
	dropMaster(silent.path)
	door := *b.Gateway
	door.NoMux = true
	fresh := *b
	fresh.Gateway = &door
	reply, err = callOnce(&fresh, request, streamPath, offset, length, sinkPath, timeout)
	var un *Unreachable
	if errors.As(err, &un) {
		return nil, &Unreachable{Msg: fmt.Sprintf("%s; %s, was dropped, and a fresh dial failed too: check the route to the door", un.Msg, silent.Error())}
	}
	return reply, err
}

func callOnce(b *Binding, request proto.Request, streamPath string, offset, length int64, sinkPath string, timeout time.Duration) (map[string]any, error) {
	if timeout <= 0 {
		timeout = callTimeout
	}
	if b.Gateway != nil && len(b.Gateway.Hosts) > 1 {
		return callHosts(b, func(one *Binding) (map[string]any, error) {
			return call(one, request, streamPath, offset, length, sinkPath, timeout)
		})
	}
	var gw *gateway
	var raw, conn net.Conn
	// A channel on a master that already stands answers fabd's hello at once; one that does not within mux_answer_s is
	// on a master whose route is gone. A call that makes the master (or shares none) waits its own timeout.
	shared, answerIn := "", time.Duration(0)
	if b.Gateway != nil {
		shared = controlPath(b.Gateway)
		if shared != "" {
			if _, err := os.Stat(shared); err == nil {
				answerIn = seconds(doorSetting(b.Gateway, "mux_answer_s"))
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
		c, err := d.Dial("unix", b.Socket)
		if err != nil {
			return nil, &Unreachable{Msg: fmt.Sprintf("connect %s: %v", b.Socket, err), Unsent: true} // no connection, no request
		}
		raw = c
	}
	conn = deadlineConn{Conn: raw, timeout: timeout}
	greet := conn
	if answerIn > 0 && answerIn < timeout {
		greet = deadlineConn{Conn: raw, timeout: answerIn}
	}
	if gw != nil {
		defer gw.close()
	} else {
		defer conn.Close()
	}
	silent := func(err error) bool {
		if answerIn > 0 && errors.Is(err, os.ErrDeadlineExceeded) {
			gw.cmd.Process.Kill() // close() reaps it
			return true
		}
		return false
	}

	op := request.Op
	hello := map[string]any{"op": "hello", "proto": Proto, "client": ClientName}
	if b.Token != nil {
		hello["token"] = *b.Token
	}
	if err := proto.WriteFrame(greet, hello); err != nil {
		if silent(err) {
			return nil, &silentMaster{path: shared, after: int64(answerIn / time.Second)}
		}
		return nil, unsent(callFailure(gw, op, err))
	}
	ack, err := readDoc(greet)
	if err != nil {
		if silent(err) {
			return nil, &silentMaster{path: shared, after: int64(answerIn / time.Second)}
		}
		return nil, unsent(callFailure(gw, op, err))
	}
	if !replyOK(ack) {
		refused := refusedFrom(ack)
		if refused.Code == codeDraining {
			return nil, draining(op, refused)
		}
		return nil, refused
	}
	request = fitted(request, ack)
	var frame any = request
	if b.Identity != "" {
		auth, err := prove(b.Identity, ack, timeout)
		if err != nil {
			return nil, err // local authentication failure, never an automatic retry
		}
		frame = provedRequest{Request: request, Auth: auth}
	}
	if err := proto.WriteFrame(conn, frame); err != nil {
		return nil, callFailure(gw, op, err)
	}
	var reply map[string]any
	if streamPath != "" {
		if sendErr := streamRaw(conn, streamPath, offset, length); sendErr != nil {
			// fabd may have answered before it read every byte (a refusal) and closed: read that answer first.
			if reply, err = readDoc(deadlineConn{Conn: raw, timeout: cutSendRead}); err != nil {
				return nil, callFailure(gw, op, sendErr)
			}
		}
	}
	if reply == nil {
		if reply, err = readDoc(conn); err != nil {
			return nil, callFailure(gw, op, err)
		}
	}
	if !replyOK(reply) {
		return nil, refusedFrom(reply)
	}
	if line, ok := reply["unchanged"].(string); ok && line != "" {
		return nil, &Unchanged{Line: line}
	}
	if sinkPath != "" {
		sink, err := os.Create(sinkPath)
		if err != nil {
			return nil, err
		}
		_, err = io.Copy(sink, conn)
		if cerr := sink.Close(); err == nil {
			err = cerr
		}
		if err != nil {
			return nil, callFailure(gw, op, err)
		}
		if cut := streamCut(gw, op); cut != nil {
			return nil, cut
		}
	}
	return reply, nil
}

// streamCut: a raw stream read to its EOF is whole only when the channel ended clean. The door's bridge exits 0 when fabd
// closes after the last byte; a dropped connection ends ssh 255 (75 from the bridge) at an EOF that looks the same, and the
// truncated stream then failed later as "unexpected end of data" naming no layer (11-14, task/12200). nil when ssh exited
// 0 or still runs.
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

// callFailure is call()'s except clause: on a gateway channel ask ssh what
// happened first — a classified refusal, the stderr tail, or nothing when
// ssh is still running — then name the op and the cause.
func callFailure(gw *gateway, op string, err error) error {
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

// fullSleep is CallRetrying's wait between full refusals; a test swaps it.
var fullSleep = time.Sleep

// CallRetrying is client.py's call_retrying: it retries on no-answer, and on fabd refusing the connection as full
// (connectionsFull), which comes before dispatch, so nothing was admitted; the request, key included, never changes, so
// a retry admits it once. The full retries back off from client.submit_full_backoff_s, doubling,
// client.submit_full_attempts times; past them the refusal stands. 12-02 02:46Z: keeper parts exited 2 at the
// per-principal connection cap and 246 modules read refused to place.
func CallRetrying(b *Binding, request proto.Request, sayKey string) (map[string]any, error) {
	attempts, backoff := doorSetting(b.Gateway, "submit_full_attempts"), doorSetting(b.Gateway, "submit_full_backoff_s")
	for tried := int64(0); ; tried++ {
		reply, err := callAnswered(b, request, sayKey)
		full := connectionsFull(err)
		if full == nil || tried >= attempts {
			return reply, err
		}
		delay := seconds(backoff) << tried
		errLine("fabd refused the connection as full (%s); asking again in %g s, %d of %d (client.submit_full_attempts)",
			full.Detail, delay.Seconds(), tried+1, attempts)
		fullSleep(delay)
	}
}

// callAnswered is one call, repeated only on no answer (retryDelays); the request, key included, never changes. sayKey
// appends the UNKNOWN retry hint, exactly as client.py does.
func callAnswered(b *Binding, request proto.Request, sayKey string) (map[string]any, error) {
	var last error
	for i := 0; i <= len(retryDelays); i++ {
		if i > 0 {
			time.Sleep(retryDelays[i-1])
		}
		reply, err := dial(b, request, "", 0, -1, "", callTimeout)
		if err == nil {
			return reply, nil
		}
		var un *Unreachable
		if !errors.As(err, &un) {
			return nil, err // a Refused is an answer; it is never retried
		}
		last = un
	}
	msg := last.Error()
	if sayKey != "" {
		msg += "; outcome UNKNOWN, retry with --key " + sayKey
	}
	return nil, &Unreachable{Msg: msg}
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
	patience := FollowPatience(b)
	job := PyStr(request.Fields["job"])
	var began time.Time
	misses := 0
	for {
		reply, err := dial(b, request, "", 0, -1, "", callTimeout)
		if err == nil {
			if !began.IsZero() {
				errLine("fabd answers again after %d s; following job %s", int64(time.Since(began)/time.Second), job)
			}
			return reply, nil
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
		delay := retryDelays[min(misses, len(retryDelays)-1)]
		if patience > 0 {
			delay = min(delay, max(0, began.Add(seconds(patience)).Sub(now)))
		}
		misses++
		time.Sleep(delay)
	}
}

// NumInt reads a reply's integer field whether the decoder kept it a
// json.Number or it arrived another way; missing reads as 0.
func NumInt(v any) int64 {
	switch n := v.(type) {
	case json.Number:
		if i, err := n.Int64(); err == nil {
			return i
		}
		if f, err := n.Float64(); err == nil {
			return int64(f)
		}
	case float64:
		return int64(n)
	case int:
		return int64(n)
	case int64:
		return n
	}
	return 0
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

// fitted is request as the fabd that answered ack (this connection's hello) can take it, as fabd/transport.py fitted: a
// submit's placement.quiet only when that fabd names PlacementQuiet among its features, and its expect.speeds_milli only
// when it names ExpectSpeeds. An older fabd refuses an unknown placement or expect field, so the job goes without it and
// places (and is judged for an overrun move) as any job does there. The caller's request and its maps are never changed:
// a reconnect to a newer fabd sends the field.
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
	fields := make(map[string]any, len(request.Fields))
	for k, v := range request.Fields {
		fields[k] = v
	}
	rest := make(map[string]any, len(inner))
	for k, v := range inner {
		if k != key {
			rest[k] = v
		}
	}
	fields[field] = rest
	request.Fields = fields
	return request
}
