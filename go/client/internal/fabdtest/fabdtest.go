// Package fabdtest is a minimal fabd for client tests: one connection per
// call, hello then one op, flat {"ok":...} replies — the wire
// fabd/server.py speaks (client/PROTOCOL.md). The handler scripts each
// op's reply; returning nil closes the connection without a reply, which
// is how a test produces the Unreachable a dead fabd gives.
package fabdtest

import (
	"encoding/json"
	"io"
	"net"
	"os"
	"path/filepath"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

// Seen is one request the fixture answered, in arrival order.
type Seen struct {
	Op     string
	Fields map[string]any
}

// Server is one fake fabd on a unix socket under a temp dir.
type Server struct {
	Socket string
	Token  string // recorded in the hello check when the test cares
	// Features is what the hello ack names in `features`: none, as a fabd before every optional feature, unless set.
	Features []string

	mu       sync.Mutex
	hellos   []map[string]any
	seen     []Seen
	streamed [][]byte // raw bytes after each source.put request frame

	// Handle answers one op request. The returned map is written verbatim
	// as the reply frame — {"ok":true,...} or {"ok":false,"error":...}.
	// A nil return closes the connection with no reply (Unreachable).
	Handle func(op string, fields map[string]any) map[string]any

	refuse func() map[string]any // RefuseHello's: a frame sent in place of the hello ack, or nil to greet

	ln   net.Listener
	dir  string
	dead chan struct{}
}

// RefuseHello makes each connection ask refuse first: a non-nil frame goes out in place of the hello ack and the
// connection closes, as server.py's _refuse_full answers a hello at stream.max_connections; nil greets as usual.
func (s *Server) RefuseHello(refuse func() map[string]any) {
	s.mu.Lock()
	s.refuse = refuse
	s.mu.Unlock()
}

// New starts a fixture whose ops go to handle. t's cleanup closes it.
func New(t testing.TB, handle func(op string, fields map[string]any) map[string]any) *Server {
	t.Helper()
	// t.TempDir includes the full test name, which can overflow sun_path
	// under a node's isolated TMPDIR before the wire test exercises anything.
	// TMPDIR itself can exceed sun_path too; only this owned socket directory
	// uses the short Unix temporary root, independently of that environment.
	dir, err := os.MkdirTemp("/tmp", "fabd-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	s := &Server{Socket: filepath.Join(dir, "fabd.sock"), Handle: handle, dead: make(chan struct{})}
	ln, err := net.Listen("unix", s.Socket)
	if err != nil {
		t.Fatalf("fabdtest: listen: %v", err)
	}
	s.ln = ln
	go s.serve()
	t.Cleanup(s.Close)
	return s
}

// Close stops accepting and shuts the listener.
func (s *Server) Close() {
	select {
	case <-s.dead:
		return
	default:
	}
	close(s.dead)
	s.ln.Close()
}

// Hellos returns the hello frames the fixture saw, in order.
func (s *Server) Hellos() []map[string]any {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := make([]map[string]any, len(s.hellos))
	copy(out, s.hellos)
	return out
}

// Seen returns the op requests the fixture answered, in order.
func (s *Server) Seen() []Seen {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := make([]Seen, len(s.seen))
	copy(out, s.seen)
	return out
}

// Streamed returns the raw bundle bytes each source.put carried, in order.
func (s *Server) Streamed() [][]byte {
	s.mu.Lock()
	defer s.mu.Unlock()
	out := make([][]byte, len(s.streamed))
	copy(out, s.streamed)
	return out
}

func (s *Server) serve() {
	for {
		conn, err := s.ln.Accept()
		if err != nil {
			return
		}
		s.serveConn(conn)
	}
}

// serveConn is one call: hello, one op, reply, close — serially, the way
// a test drives the client (never two calls in flight).
func (s *Server) serveConn(conn net.Conn) {
	defer conn.Close()
	var hello map[string]any
	if err := proto.ReadFrame(conn, &hello); err != nil {
		return
	}
	s.mu.Lock()
	s.hellos = append(s.hellos, hello)
	refuse := s.refuse
	features := append([]string{}, s.Features...)
	s.mu.Unlock()
	if refuse != nil {
		if frame := refuse(); frame != nil {
			proto.WriteFrame(conn, frame)
			return
		}
	}
	if hello["op"] != "hello" {
		proto.WriteFrame(conn, map[string]any{
			"ok": false, "error": "HELLO_REQUIRED", "detail": "first frame must be hello"})
		return
	}
	ack := map[string]any{
		"ok": true, "proto": 1, "server": "fabdtest/0.1",
		"min_proto": 1, "max_proto": 1, "domain_id": "dom_test",
		"features": features, "principal": "prn_test",
	}
	if err := proto.WriteFrame(conn, ack); err != nil {
		return
	}
	var request map[string]any
	if err := proto.ReadFrame(conn, &request); err != nil {
		return
	}
	op, _ := request["op"].(string)
	fields := make(map[string]any, len(request))
	for k, v := range request {
		if k != "op" {
			fields[k] = v
		}
	}
	s.mu.Lock()
	s.seen = append(s.seen, Seen{Op: op, Fields: fields})
	s.mu.Unlock()
	// source.put's bundle is raw bytes after the request frame, exactly
	// `size` of them — read before the reply, as server.py's recv does.
	if op == "source.put" {
		if size, ok := fields["size"].(float64); ok && size > 0 {
			buf := make([]byte, int64(size))
			if _, err := io.ReadFull(conn, buf); err == nil {
				s.mu.Lock()
				s.streamed = append(s.streamed, buf)
				s.mu.Unlock()
			}
		}
	}
	reply := s.Handle(op, fields)
	if reply == nil {
		return // closed with no reply: the client's Unreachable
	}
	proto.WriteFrame(conn, reply)
}

// MustJSON marshals v for a fixture reply field — tests build replies as
// plain maps; this is here so a handler can embed a JSON string the way
// job.submit's receipt arrives.
func MustJSON(v any) string {
	data, err := json.Marshal(v)
	if err != nil {
		panic(err)
	}
	return string(data)
}

// Job is a minimal terminal job doc for job.wait/job.get replies; fields
// merge over the defaults so a test sets only what it asserts on.
func Job(state string, fields map[string]any) map[string]any {
	doc := map[string]any{
		"job_id": "job_test", "state": state, "revision": 1,
		"node": "node_test", "terminal": true, "exit_code": 0,
	}
	for k, v := range fields {
		doc[k] = v
	}
	return doc
}

// Env binds a client root the way cmd_* tests need: FABD_SOCKET and
// FABD_TOKEN_FILE plus the project/repo the conf would carry.
func Env(t testing.TB, s *Server, project, repo string) {
	t.Helper()
	tokenFile := filepath.Join(t.TempDir(), "token")
	if err := os.WriteFile(tokenFile, []byte("tok_test\n"), 0o600); err != nil {
		t.Fatalf("fabdtest: token file: %v", err)
	}
	t.Setenv("FABD_SOCKET", s.Socket)
	t.Setenv("FABD_TOKEN_FILE", tokenFile)
	t.Setenv("FABD_PROJECT", project)
	t.Setenv("FABD_REPO", repo)
}
