// One channel of a door carries every job this process waits for: job.wait_mux, its reconnect, and the followers that share it.
package fabd

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"net"
	"slices"
	"sync"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// WaitMuxFeature is the exact hello capability required before sending the opener.
const WaitMuxFeature = "job-wait-mux/1"

const WaitMuxFollowFeature = "job-wait-mux-follow/1"

// WaitMuxHeldFeature is the hello capability of a fabd that holds a stream's waits side by side and cancels them one by
// one; without it a second wait on a stream lies unread until the first is answered.
const WaitMuxHeldFeature = "job-wait-mux-held/1"

const waitMuxOp = "job.wait.mux"

// LogWaitFeature is the hello capability of a fabd whose streams follow logs too.
const LogWaitFeature = "job-log-wait/1"

// errNoLogWait: the stream's fabd holds no log reads, so a follow pages the log between waits as before.
var errNoLogWait = errors.New("this fabd holds no log reads")

// A post-hello wire refusal is an answer, not connection admission. In
// particular it cannot trigger another negotiation that might select legacy.
// The one exception is fabd refusing the read as full (connectionsFull: its
// wait pool at the opener, the principal's count at a member wait), which
// admitted nothing: followAnswered reads it as no answer within
// client.follow_patience_s, as it does a full hello, and asks again after
// reconnectDelay's jittered draw.
type waitMuxAnswer struct{ *Refused }

// EnableWaitMux opts a gateway Binding into one read-only wait stream for
// project. Call it before sharing or copying b. Only CallFollowing's job.wait
// uses it; other calls retain their original transport. CloseWaitMux ends the
// scope for b and any copies made after opt-in.
func (b *Binding) EnableWaitMux(project string) error {
	return b.enableWaitMux(project, "")
}

// enableWaitMux is EnableWaitMux whose stream opens only where the hello also names need ("" needs nothing more);
// elsewhere each wait goes legacy on the channel that said hello.
func (b *Binding) enableWaitMux(project, need string) error {
	if b.Gateway == nil || b.Socket != "" || b.Token != nil || b.Identity != "" || project == "" {
		return &Refused{Code: "INVALID", Detail: "job.wait.mux requires an SSH gateway binding and a pinned project"}
	}
	if b.waitMux != nil {
		return &Refused{Code: "INVALID", Detail: "job.wait.mux is already scoped to this binding"}
	}
	door := *b.Gateway
	door.Hosts = slices.Clone(door.Hosts)
	door.Tuned = maps.Clone(door.Tuned)
	ctx, cancel := context.WithCancel(context.Background())
	b.waitMux = &waitMuxBinding{
		binding: Binding{Project: project, Gateway: &door}, ctx: ctx, cancel: cancel,
		opening: make(chan struct{}, 1), need: need,
	}
	return nil
}

// CloseWaitMux stops new and pending wait reads and reaps the shared channel.
// It is safe to call concurrently and repeatedly. It does not cancel any job
// or close the OpenSSH master (which can still serve unrelated calls).
func (b *Binding) CloseWaitMux() {
	if scope := b.waitMux; scope != nil {
		scope.cancel()
		scope.opening <- struct{}{}
		defer func() { <-scope.opening }()
		if s := scope.stream; s != nil {
			s.conn.raw.Close()
			<-s.done
		}
	}
}

// FollowScope is b with its job.wait reads on one job.wait.mux stream for project, and the func that ends that stream.
// A follow's waits then share one authenticated channel instead of dialing a new one each. A binding that cannot carry
// the stream (no gateway door, a socket, token or identity binding, no project) or is already scoped comes back as it
// is, with an end that does nothing. b itself is never changed: the scope lives on a copy.
func FollowScope(b *Binding, project string) (*Binding, func()) {
	if b == nil || b.waitMux != nil || b.Gateway == nil || b.Socket != "" || b.Token != nil || b.Identity != "" || project == "" {
		return b, func() {}
	}
	scoped := *b
	if scoped.enableWaitMux(project, WaitMuxFollowFeature) != nil {
		return b, func() {}
	}
	return &scoped, scoped.CloseWaitMux
}

type waitMuxBinding struct {
	binding   Binding // authentication, host policy, and project snapshotted at opt-in
	ctx       context.Context
	cancel    context.CancelFunc
	opening   chan struct{}  // serializes connection negotiation, never a legacy or mux wait
	need      string         // a hello capability the stream needs besides WaitMuxFeature; "" for none
	isCarrier bool           // this is the carrier's own stream: it asks fabd, never a carrier
	stream    *waitMuxStream // guarded by opening
}

func waitMuxClosed() *Refused {
	return &Refused{Code: "WAIT_MUX_CLOSED", Detail: "the binding's job.wait.mux scope is closed"}
}

func waitMuxProtocol(detail string) *Refused {
	return &Refused{Code: "INVALID", Detail: waitMuxOp + ": " + detail}
}

// logWaitFields are what a held job.log may say: from which byte (offset) of which attempt's log it reads, for how long
// (wait_ms), and whether its caller knows already that the log cannot be read (unread).
var logWaitFields = []string{"project", "job", "offset", "attempt", "unread", "wait_ms"}

func (m *waitMuxBinding) follow(ctx context.Context, request proto.Request, lead bool) (map[string]any, error) {
	if m.ctx.Err() != nil {
		return nil, waitMuxClosed()
	}
	if Str(request.Fields["project"]) != m.binding.Project {
		return nil, &Refused{Code: "DENIED", Detail: "job.wait project does not match the binding's pinned project"}
	}
	if Str(request.Fields["job"]) == "" || request.Auth != nil || request.Event != "" || len(request.Payload) != 0 {
		return nil, waitMuxProtocol("job.wait must name a job and carry no extra protocol fields")
	}
	fields := []string{"project", "job", "seen_revision", "timeout_ms"}
	if request.Op == "job.log" {
		fields = logWaitFields
	}
	for k := range request.Fields {
		if !slices.Contains(fields, k) {
			return nil, waitMuxProtocol(fmt.Sprintf("unsupported %s field %q", request.Op, k))
		}
	}
	ctx, cancel := context.WithCancel(ctx)
	stop := context.AfterFunc(m.ctx, cancel)
	defer stop()
	defer cancel()
	reply, err := followAnswered(ctx, &m.binding, lead, request, func(ctx context.Context, reached func()) (map[string]any, error) {
		return m.once(ctx, request, reached)
	})
	if m.ctx.Err() != nil && errors.Is(err, context.Canceled) {
		return nil, waitMuxClosed()
	}
	return reply, err
}

func (m *waitMuxBinding) once(ctx context.Context, request proto.Request, reached func()) (map[string]any, error) {
	s, legacy, host, err := m.acquire(ctx)
	if err != nil {
		return nil, err
	}
	if legacy != nil || s.host != "" { // a carrier that answers says nothing yet of its fabd
		reached()
	}
	if legacy != nil {
		// Use the very channel whose successful hello lacked the capability.
		// A second dial might reach a different peer; never infer its capabilities.
		defer legacy.close()
		if request.Op == "job.log" {
			return nil, errNoLogWait
		}
		reply, err := legacy.exchange(ctx, &m.binding, request, nil, sinkTo{}, callTimeout)
		m.forgetOnLoss(host, err)
		return reply, err
	}
	return s.wait(ctx, request)
}

func (m *waitMuxBinding) forgetOnLoss(host string, err error) {
	var un *Unreachable
	if host != "" && len(m.binding.Gateway.Hosts) > 1 && errors.As(err, &un) && heldHost(m.binding.Gateway) == host {
		forgetHost(m.binding.Gateway)
	}
}

type waitNegotiation struct {
	conn    *callConn
	host    string
	maxJobs int64 // zero only when a successful hello did not advertise mux
	logs    bool  // the hello names LogWaitFeature
}

func (m *waitMuxBinding) acquire(ctx context.Context) (*waitMuxStream, *callConn, string, error) {
	select {
	case m.opening <- struct{}{}:
		defer func() { <-m.opening }()
	case <-ctx.Done():
		return nil, nil, "", ctx.Err()
	}
	if m.ctx.Err() != nil {
		return nil, nil, "", waitMuxClosed()
	}
	if m.stream != nil {
		select {
		case <-m.stream.done:
			m.stream = nil
		default:
			return m.stream, nil, m.stream.host, nil
		}
	}
	negotiated := m.carried(ctx)
	if negotiated == nil {
		var err error
		negotiated, err = throughDrain(ctx, m.binding.Gateway, waitMuxOp, func() (*waitNegotiation, error) {
			return routeCall(&m.binding, waitMuxOp, func(one *Binding) (*waitNegotiation, error) {
				return negotiateWait(ctx, one, m.need, callTimeout)
			})
		})
		if err != nil {
			return nil, nil, "", err
		}
	}
	if negotiated.maxJobs == 0 {
		return nil, negotiated.conn, negotiated.host, nil
	}
	// The winning caller's context owned the opening handshake only. From
	// here on, closing its own wait must not close any other member's read.
	c := negotiated.conn
	if !c.stop() {
		c.close()
		return nil, nil, "", ctx.Err()
	}
	c.stop = nil
	if err := c.raw.SetDeadline(time.Time{}); err != nil {
		c.close()
		return nil, nil, "", unreachable(waitMuxOp, err)
	}
	s := &waitMuxStream{
		conn: c, host: negotiated.host, scope: m, maxJobs: negotiated.maxJobs, logs: negotiated.logs, done: make(chan struct{}),
		pending: make(map[int64]waitMember), jobs: make(map[string]bool),
	}
	m.stream = s
	go s.readReplies()
	return s, nil, s.host, nil
}

func negotiateWait(ctx context.Context, b *Binding, need string, timeout time.Duration) (*waitNegotiation, error) {
	c, err := openCall(ctx, b, waitMuxOp, timeout)
	if err != nil {
		return nil, err
	}
	host := "" // a carrier's stream names no address to forget
	if b.Gateway != nil {
		host = b.Gateway.Host
	}
	take := false
	defer func() {
		if !take {
			c.close()
		}
	}()
	named, needed, logs := false, need == "", false
	if features, ok := c.ack["features"]; ok {
		list, ok := features.([]any)
		if !ok {
			return nil, waitMuxProtocol("hello features is not a list")
		}
		for _, value := range list {
			feature, ok := value.(string)
			if !ok {
				return nil, waitMuxProtocol("hello feature is not a string")
			}
			named = named || feature == WaitMuxFeature
			needed = needed || feature == need
			logs = logs || feature == LogWaitFeature
		}
	}
	if !named || !needed {
		take = true
		return &waitNegotiation{conn: c, host: host}, nil
	}
	reply, err := c.exchange(ctx, b, proto.Request{Op: waitMuxOp, Fields: map[string]any{"project": b.Project}}, nil, sinkTo{}, timeout)
	var refused *Refused
	var unchanged *Unchanged
	switch {
	case errors.As(err, &refused):
		return nil, waitMuxAnswer{refused} // a full one (fabd's wait pool) is no answer yet: followAnswered asks again
	case errors.As(err, &unchanged):
		return nil, waitMuxProtocol("unexpected unchanged opener reply")
	case err != nil:
		return nil, err
	}
	maxJobs, ok := positiveWireInt(reply["max_jobs"])
	if !ok {
		return nil, waitMuxProtocol("opener did not return a positive max_jobs")
	}
	take = true
	return &waitNegotiation{conn: c, host: host, maxJobs: maxJobs, logs: logs}, nil
}

func positiveWireInt(v any) (int64, bool) {
	n, ok := v.(json.Number)
	if !ok {
		return 0, false
	}
	i, err := n.Int64()
	return i, err == nil && i > 0
}

type waitMuxStream struct {
	conn    *callConn
	host    string
	scope   *waitMuxBinding
	maxJobs int64
	logs    bool          // it carries log reads
	done    chan struct{} // closed only after the failed or closed channel is reaped

	writeMu     sync.Mutex // frames must be whole, and a cancel precedes reuse of its job slot
	writeBroken bool       // guarded by writeMu; the reader classifies the failed channel
	mu          sync.Mutex // never held across I/O; the sole reader delivers out of order
	next        int64
	pending     map[int64]waitMember
	jobs        map[string]bool
	err         error // stream failure, published before done closes
}

type waitMember struct {
	job   string
	reply chan waitResult
}

type waitResult struct {
	doc map[string]any
	err error
}

func (s *waitMuxStream) wait(ctx context.Context, request proto.Request) (map[string]any, error) {
	id, reply, err := s.sendWait(ctx, request)
	if err != nil {
		return nil, err
	}
	timer := time.NewTimer(callTimeout)
	defer timer.Stop()
	select {
	case result := <-reply:
		return result.doc, result.err
	case <-s.done:
		// An answer followed by EOF can make both channels ready. The answer wins.
		select {
		case result := <-reply:
			return result.doc, result.err
		default:
			return nil, s.err
		}
	case <-ctx.Done():
		s.cancelWait(id)
		return nil, ctx.Err()
	case <-timer.C:
		// A stalled member cannot wait indefinitely behind other healthy
		// results. Retire the channel and let the reads reconnect, not the jobs.
		s.conn.raw.Close()
		<-s.done
		return nil, s.err
	}
}

func (s *waitMuxStream) sendWait(ctx context.Context, request proto.Request) (int64, <-chan waitResult, error) {
	s.writeMu.Lock()
	defer s.writeMu.Unlock()
	if err := ctx.Err(); err != nil {
		return 0, nil, err
	}
	if s.writeBroken {
		return 0, nil, nil // do not write into a cut frame; wait for the reader's verdict
	}

	s.mu.Lock()
	if s.err != nil {
		err := s.err
		s.mu.Unlock()
		return 0, nil, err
	}
	job, log := Str(request.Fields["job"]), request.Op == "job.log"
	if log && !s.logs {
		s.mu.Unlock()
		return 0, nil, errNoLogWait
	}
	if !log && s.jobs[job] || int64(len(s.pending)) >= s.maxJobs {
		s.mu.Unlock()
		return 0, nil, &Refused{Code: "BACKPRESSURE", Detail: "job.wait.mux already holds this job or its maximum number of waits"}
	}
	id := s.next + 1
	// Pre-encode before publishing an ID. Caller data that cannot be encoded
	// must not damage the stream or leave a member waiting for a reply.
	words := map[string]any{"op": "wait", "id": id, "job": job,
		"seen_revision": request.Fields["seen_revision"], "timeout_ms": request.Fields["timeout_ms"]}
	if log {
		words = maps.Clone(request.Fields)
		delete(words, "project")
		words["op"], words["id"] = "log", id
	}
	frame, err := json.Marshal(words)
	if err != nil || len(frame) > proto.MaxFrameBytes {
		s.mu.Unlock()
		return 0, nil, waitMuxProtocol("job.wait is not an encodable frame within the size limit")
	}
	s.next = id
	reply := make(chan waitResult, 1)
	if log {
		s.pending[id] = waitMember{reply: reply} // readers of one log stand side by side, each at its own byte
	} else {
		s.pending[id] = waitMember{job: job, reply: reply}
		s.jobs[job] = true
	}
	s.mu.Unlock()
	s.writeFrame(json.RawMessage(frame))
	return id, reply, nil
}

func (s *waitMuxStream) cancelWait(id int64) {
	s.writeMu.Lock()
	defer s.writeMu.Unlock()
	s.mu.Lock()
	member, pending := s.pending[id]
	if s.err != nil || !pending {
		s.mu.Unlock()
		return // already answered or closing; the peer removes its own member
	}
	delete(s.pending, id)
	delete(s.jobs, member.job)
	s.mu.Unlock()
	if !s.writeBroken {
		s.writeFrame(map[string]any{"op": "cancel", "id": id})
	}
}

func (s *waitMuxStream) writeFrame(frame any) {
	raw := s.conn.raw
	raw.SetWriteDeadline(time.Now().Add(cutSendRead))
	if err := proto.WriteFrame(raw, frame); err != nil {
		s.writeBroken = true
		// A peer may have refused and closed while we wrote; let the sole
		// reader see that refusal before attributing the break to transport.
		raw.SetReadDeadline(time.Now().Add(cutSendRead))
	}
}

func (s *waitMuxStream) readReplies() {
	err := s.receive()
	s.scope.forgetOnLoss(s.host, err)
	s.mu.Lock()
	s.err = err
	s.pending, s.jobs = nil, nil
	s.mu.Unlock()
	s.conn.close()
	close(s.done)
}

func (s *waitMuxStream) receive() error {
	for {
		doc, err := readDoc(s.conn.raw)
		if err != nil {
			if s.scope.ctx.Err() != nil {
				return waitMuxClosed()
			}
			var network net.Error
			if errors.As(err, &network) || errors.Is(err, io.EOF) || errors.Is(err, io.ErrUnexpectedEOF) {
				return callFailure(s.conn.gw, waitMuxOp, err)
			}
			return waitMuxProtocol(err.Error())
		}
		ok, valid := doc["ok"].(bool)
		if !valid {
			return waitMuxProtocol("reply is missing its boolean ok")
		}
		value, correlated := doc["id"]
		if !correlated && !ok {
			if Str(doc["error"]) == codeDraining {
				return unreachable(waitMuxOp, refusedFrom(doc))
			}
			return waitMuxAnswer{refusedFrom(doc)}
		}
		id, valid := positiveWireInt(value)
		s.mu.Lock()
		if !valid || id > s.next {
			s.mu.Unlock()
			return waitMuxProtocol("reply has no issued request ID")
		}
		if member, pending := s.pending[id]; pending {
			delete(s.pending, id)
			delete(s.jobs, member.job)
			if ok {
				member.reply <- waitResult{doc: doc}
			} else {
				member.reply <- waitResult{err: waitMuxAnswer{refusedFrom(doc)}}
			}
		}
		// An already retired ID can race a member cancel. Never reuse IDs
		// on a channel or let a late reply satisfy a different job's wait.
		s.mu.Unlock()
	}
}
