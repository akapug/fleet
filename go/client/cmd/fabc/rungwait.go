package main

// Private IPC for one push rung. The parent sends an already-connected Unix
// stream endpoint per child; there is no address, discovery, or general RPC.
// On each stream: one hello to pin project and door, then serial job.waits.

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/binary"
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
	"sync"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

const (
	rungWaitBrokerFlag = "--rung-wait-broker"
	rungWaitClientFlag = "--rung-wait-client"
	rungWaitFDEnv      = "FAB_RUNG_WAIT_FD"
	rungWaitVersion    = 1
	rungWaitClients    = 128
	rungWaitInput      = 4 << 10
	rungWaitOutput     = proto.MaxFrameBytes
	rungWaitIO         = 5 * time.Second
	rungWaitMaxPollMS  = 30_000 // FollowSeeingVia's job.wait timeout.
)

type rungWaitBinding struct {
	Version int    `json:"version"`
	Project string `json:"project"`
	Door    string `json:"door"`
}

func rungWaitScope(b *fabd.Binding, project string) (rungWaitBinding, error) {
	// Door is the resolved, credential-free configuration (including the paths,
	// not the contents, of the identity and known_hosts files). Hash the entire
	// value so new route, tuning, or authentication-path fields cannot be missed.
	if b.Gateway == nil || project == "" {
		return rungWaitBinding{}, errors.New("rung wait needs a bound project and SSH door")
	}
	body, err := json.Marshal(b.Gateway)
	if err != nil {
		return rungWaitBinding{}, errors.New("cannot fingerprint rung wait SSH door")
	}
	return rungWaitBinding{rungWaitVersion, project, fmt.Sprintf("%x", sha256.Sum256(body))}, nil
}

type rungWaitRequest struct {
	Job          string `json:"job"`
	SeenRevision *int64 `json:"seen_revision"`
	TimeoutMS    int64  `json:"timeout_ms"`
}

func (r rungWaitRequest) valid() bool {
	if !strings.HasPrefix(r.Job, "job_") || len(r.Job) != len("job_")+24 ||
		r.TimeoutMS <= 0 || r.TimeoutMS > rungWaitMaxPollMS || (r.SeenRevision != nil && *r.SeenRevision < 0) {
		return false
	}
	_, err := hex.DecodeString(r.Job[len("job_"):])
	return err == nil && r.Job == strings.ToLower(r.Job)
}

type rungWaitRefusal struct {
	Code   string `json:"code"`
	Detail string `json:"detail"`
}

type rungWaitReply struct {
	Ready       bool              `json:"ready,omitempty"`
	Doc         map[string]any    `json:"doc,omitempty"`
	Refused     *rungWaitRefusal  `json:"refused,omitempty"`
	Unreachable *fabd.Unreachable `json:"unreachable,omitempty"`
	Failed      bool              `json:"failed,omitempty"`
}

type rungWaitCall func(context.Context, *fabd.Binding, proto.Request) (map[string]any, error)

func isRungWaitBrokerArgs(argv []string) bool {
	return len(argv) == 3 && argv[0] == "--repo" && filepath.IsAbs(argv[1]) && argv[2] == rungWaitBrokerFlag
}

func cmdRungWaitBroker() int {
	ctl, parent, err := rungWaitSocket(os.Stdin, syscall.SOCK_SEQPACKET, nil)
	if err != nil {
		return die("fab: " + err.Error())
	}
	defer ctl.Close()
	b, err := fabd.Bind("") // The regular front already routed this --repo's environment.
	if err != nil {
		return die("fab: cannot bind rung wait broker")
	}
	var scope rungWaitBinding
	if b.Gateway != nil {
		scope, err = rungWaitScope(b, b.Project)
		if err != nil {
			return die("fab: " + err.Error())
		}
		if err := b.EnableWaitMux(scope.Project); err != nil {
			return die("fab: " + err.Error())
		}
		defer b.CloseWaitMux()
	}
	if err := serveRungWaitBroker(ctl, parent, b, scope, fabd.CallFollowingContext); err != nil {
		return die("fab: rung wait broker lost its control socket")
	}
	return 0
}

// rungWaitSocket consumes file, returning a pollable CLOEXEC duplicate only
// for a connected Unix socket of the requested kind. SO_PEERCRED describes
// the creator of a Linux socketpair, even after its other end is inherited.
type rungWaitPeer struct {
	Pid int32
	Uid uint32
	Gid uint32
}

func rungWaitSocket(file *os.File, kind int, parent *rungWaitPeer) (*net.UnixConn, *rungWaitPeer, error) {
	defer file.Close()
	fd := int(file.Fd())
	socketType, err := syscall.GetsockoptInt(fd, syscall.SOL_SOCKET, syscall.SO_TYPE)
	if err != nil || socketType != kind {
		return nil, nil, errors.New("rung wait descriptor has the wrong socket type")
	}
	addr, err := syscall.Getpeername(fd)
	if _, ok := addr.(*syscall.SockaddrUnix); err != nil || !ok {
		return nil, nil, errors.New("rung wait descriptor is not a connected Unix socket")
	}
	peer, err := rungWaitPeerCred(fd)
	if err != nil || peer == nil || (parent != nil && *peer != *parent) {
		return nil, nil, errors.New("rung wait descriptor does not belong to the control peer")
	}
	conn, err := net.FileConn(file)
	if err != nil {
		return nil, nil, err
	}
	local, ok := conn.(*net.UnixConn)
	if !ok {
		conn.Close()
		return nil, nil, errors.New("rung wait descriptor is not Unix")
	}
	return local, peer, nil
}

func inheritedRungWait() (*net.UnixConn, error) {
	fd, err := strconv.ParseUint(os.Getenv(rungWaitFDEnv), 10, 31)
	if err != nil || fd < 3 {
		return nil, errors.New("invalid inherited rung wait descriptor")
	}
	syscall.CloseOnExec(int(fd))
	conn, _, err := rungWaitSocket(os.NewFile(uintptr(fd), "rung-wait-client"), syscall.SOCK_STREAM, nil)
	return conn, err
}

// The idle read itself has no timer: a child can still be uploading before
// its first wait. Once a peer starts a frame, it has a bounded assembly time.
func readRungWait(conn *net.UnixConn, dst any, max uint32, timeFrame bool) error {
	var header [4]byte
	if _, err := io.ReadFull(conn, header[:1]); err != nil {
		return err
	}
	if timeFrame {
		conn.SetReadDeadline(time.Now().Add(rungWaitIO))
		defer conn.SetReadDeadline(time.Time{})
	}
	if _, err := io.ReadFull(conn, header[1:]); err != nil {
		return err
	}
	size := binary.BigEndian.Uint32(header[:])
	if size == 0 || size > max {
		return errors.New("invalid rung wait frame size")
	}
	body := make([]byte, size)
	if _, err := io.ReadFull(conn, body); err != nil {
		return err
	}
	dec := json.NewDecoder(bytes.NewReader(body))
	dec.DisallowUnknownFields()
	dec.UseNumber()
	if err := dec.Decode(dst); err != nil {
		return err
	}
	if err := dec.Decode(new(any)); err != io.EOF {
		return errors.New("trailing rung wait frame data")
	}
	return nil
}

func writeRungWait(conn *net.UnixConn, value any, max uint32) error {
	body, err := json.Marshal(value)
	if err != nil {
		return err
	}
	if len(body) == 0 || len(body) > int(max) {
		return errors.New("invalid rung wait frame size")
	}
	var header [4]byte
	binary.BigEndian.PutUint32(header[:], uint32(len(body)))
	conn.SetWriteDeadline(time.Now().Add(rungWaitIO))
	defer conn.SetWriteDeadline(time.Time{})
	parts := net.Buffers{header[:], body}
	_, err = parts.WriteTo(conn)
	return err
}

// recvRungWaitFD gets one w packet and exactly one fd. ReadMsgUnix sets
// MSG_CMSG_CLOEXEC on Linux; even rejected rights are closed before returning.
func recvRungWaitFD(ctl *net.UnixConn) (int, error) {
	var packet [1]byte
	oob := make([]byte, syscall.CmsgSpace(4*8))
	n, oobn, flags, _, err := ctl.ReadMsgUnix(packet[:], oob)
	if err != nil {
		return -1, err
	}
	if n == 0 && oobn == 0 {
		return -1, io.EOF
	}
	messages, err := syscall.ParseSocketControlMessage(oob[:oobn])
	valid := err == nil && len(messages) == 1 && n == 1 && packet[0] == 'w' && flags&(syscall.MSG_TRUNC|syscall.MSG_CTRUNC) == 0
	var rights []int
	for _, m := range messages {
		fds, err := syscall.ParseUnixRights(&m)
		valid = valid && err == nil
		rights = append(rights, fds...)
	}
	if valid && len(rights) == 1 {
		return rights[0], nil
	}
	for _, fd := range rights {
		syscall.Close(fd)
	}
	return -1, nil
}

func serveRungWaitBroker(ctl *net.UnixConn, parent *rungWaitPeer, b *fabd.Binding, scope rungWaitBinding, wait rungWaitCall) error {
	ctx, cancel := context.WithCancel(context.Background())
	var children sync.WaitGroup
	defer func() { cancel(); children.Wait() }()
	lim := make(chan struct{}, rungWaitClients)
	for {
		fd, err := recvRungWaitFD(ctl)
		if errors.Is(err, io.EOF) {
			return nil
		}
		if err != nil {
			return err
		}
		if fd < 0 {
			continue
		}
		if b.Gateway == nil {
			// Local children close/ignore their endpoints and use ordinary waits.
			syscall.Close(fd)
			continue
		}
		select {
		case lim <- struct{}{}:
		default:
			syscall.Close(fd)
			continue
		}
		conn, _, err := rungWaitSocket(os.NewFile(uintptr(fd), "rung-wait-peer"), syscall.SOCK_STREAM, parent)
		if err != nil {
			<-lim
			continue
		}
		children.Add(1)
		go func() {
			defer children.Done()
			defer func() { <-lim }()
			serveRungWaitChild(ctx, conn, b, scope, wait)
		}()
	}
}

func serveRungWaitChild(ctx context.Context, conn *net.UnixConn, b *fabd.Binding, scope rungWaitBinding, wait rungWaitCall) {
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()
	defer conn.Close()
	stop := context.AfterFunc(ctx, func() { conn.Close() })
	defer stop()
	conn.SetReadDeadline(time.Now().Add(rungWaitIO))
	var offered rungWaitBinding
	if readRungWait(conn, &offered, rungWaitInput, false) != nil || offered != scope {
		return
	}
	if writeRungWait(conn, rungWaitReply{Ready: true}, rungWaitInput) != nil {
		return
	}
	conn.SetReadDeadline(time.Time{})

	// Reading remains armed during the remote call: EOF, a malformed frame,
	// or over-pipelining cancels only this child's wait, without a timer poll.
	requests, stopped := make(chan rungWaitRequest, 1), make(chan struct{})
	go func() {
		defer close(stopped)
		defer cancel()
		for {
			var req rungWaitRequest
			if readRungWait(conn, &req, rungWaitInput, true) != nil || !req.valid() {
				return
			}
			select {
			case requests <- req:
			default:
				return
			}
		}
	}()
	defer func() { conn.Close(); <-stopped }()
	for {
		select {
		case <-ctx.Done():
			return
		case req := <-requests:
			if ctx.Err() != nil {
				return
			}
			// The message has no op, project, or auth; only the matched binding
			// names the job.read scope, and its SSH peer authorizes every wait.
			var seen any
			if req.SeenRevision != nil {
				seen = *req.SeenRevision
			}
			doc, err := wait(ctx, b, proto.Request{Op: "job.wait", Fields: map[string]any{
				"project": scope.Project, "job": req.Job, "seen_revision": seen, "timeout_ms": req.TimeoutMS,
			}})
			var refuse *fabd.Refused
			var unreachable *fabd.Unreachable
			var reply rungWaitReply
			switch {
			case err == nil:
				reply.Doc = doc
			case errors.As(err, &refuse):
				reply.Refused = &rungWaitRefusal{refuse.Code, refuse.Detail}
			case errors.As(err, &unreachable):
				reply.Unreachable = unreachable
			default:
				reply.Failed = true
			}
			if ctx.Err() != nil || writeRungWait(conn, reply, rungWaitOutput) != nil {
				return
			}
		}
	}
}

func matchRungWait(conn *net.UnixConn, b *fabd.Binding, project string) error {
	scope, err := rungWaitScope(b, project)
	if err != nil {
		return err
	}
	if err := writeRungWait(conn, scope, rungWaitInput); err == nil {
		conn.SetReadDeadline(time.Now().Add(rungWaitIO))
		defer conn.SetReadDeadline(time.Time{})
		var reply rungWaitReply
		if readRungWait(conn, &reply, rungWaitInput, false) == nil && reply.Ready &&
			reply.Doc == nil && reply.Refused == nil && reply.Unreachable == nil && !reply.Failed {
			return nil
		}
	}
	return errors.New("no matching rung wait broker for the bound project and SSH door; no job submitted")
}

// A matched broker can die while source or input is being shipped. Check for
// already-observable loss once more just before submit; an idle broker has no
// unsolicited data. This cannot promise liveness after the submit starts.
func rungWaitIdle(conn *net.UnixConn) bool {
	raw, err := conn.SyscallConn()
	if err != nil {
		return false
	}
	idle := false
	err = raw.Control(func(fd uintptr) {
		var peek [1]byte
		_, _, err := syscall.Recvfrom(int(fd), peek[:], syscall.MSG_DONTWAIT|syscall.MSG_PEEK)
		idle = errors.Is(err, syscall.EAGAIN)
	})
	return err == nil && idle
}

func callRungWait(conn *net.UnixConn, request proto.Request) (map[string]any, error) {
	job, _ := request.Fields["job"].(string)
	lost := func() error {
		conn.Close()
		return &fabd.Unreachable{Msg: "rung wait broker gave no complete answer; `fab job wait " + job + "` follows the job again"}
	}
	req := rungWaitRequest{Job: job, TimeoutMS: fabd.NumInt(request.Fields["timeout_ms"])}
	if seen := request.Fields["seen_revision"]; seen != nil {
		n, ok := fabd.NumIntOK(seen)
		if !ok {
			return nil, errors.New("invalid rung wait revision")
		}
		req.SeenRevision = &n
	}
	if request.Op != "job.wait" || !req.valid() {
		return nil, errors.New("invalid rung wait request")
	}
	if writeRungWait(conn, req, rungWaitInput) != nil {
		return nil, lost()
	}
	// Arrival can take all of fabd's configured follow patience (possibly
	// unlimited). EOF is immediate; only a partial response has a local timer.
	var reply rungWaitReply
	if readRungWait(conn, &reply, rungWaitOutput, true) != nil || reply.Ready {
		return nil, lost()
	}
	switch {
	case reply.Doc != nil && reply.Refused == nil && reply.Unreachable == nil && !reply.Failed:
		return reply.Doc, nil
	case reply.Doc == nil && reply.Refused != nil && reply.Refused.Code != "" && reply.Unreachable == nil && !reply.Failed:
		return nil, &fabd.Refused{Code: reply.Refused.Code, Detail: reply.Refused.Detail}
	case reply.Doc == nil && reply.Refused == nil && reply.Unreachable != nil && reply.Unreachable.Msg != "" && !reply.Failed:
		return nil, reply.Unreachable
	case reply.Doc == nil && reply.Refused == nil && reply.Unreachable == nil && reply.Failed:
		return nil, errors.New("rung wait failed before producing a job document")
	default:
		return nil, lost()
	}
}
