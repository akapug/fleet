// Package sock is the client's fleetd transport: dial, handshake, call.
// One connection per call (PROTOCOL.md); unix socket only in v1.
//
// Path resolution FAILS CLOSED on any explicit selection (PROTOCOL.md v1.1):
// $FLEETD_SOCK or $FLEET_HOME/$MELD_HOME each name exactly one candidate and
// an absent socket is an error — never a silent fallthrough to ~/.fleet,
// which would let a staging client reach production fleetd.
package sock

import (
	"context"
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

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
)

// Resolve names the one socket a call may reach: $FLEETD_SOCK, else
// <fleet home>/_global/run/fleetd.sock. An explicit selection is the only
// candidate, so an absent socket is a dial error, never a fallthrough. The root
// is envhome's, the same lookup fleet_home() makes, so `~` and relative
// spellings of $FLEET_HOME land where the Python side lands. "" when no root
// resolves; the dial then reports it.
func Resolve() string {
	if p := os.Getenv("FLEETD_SOCK"); p != "" {
		return p
	}
	global, err := envhome.GlobalDir()
	if err != nil {
		return ""
	}
	return filepath.Join(global, "run", "fleetd.sock")
}

// StateRoot derives the fleetd state root from a socket path: the socket's
// grandparent directory. PROTOCOL.md fixes the socket at
// <state_root>/run/fleetd.sock, so Dir(Dir(sock)) is the root — a
// noncanonical socket derives whatever grandparent it has.
func StateRoot(sockPath string) string {
	return filepath.Dir(filepath.Dir(sockPath))
}

// Client is a connected, handshaken fleetd session for one call.
type Client struct {
	conn   net.Conn
	ack    proto.HelloAck
	path   string
	key    *seatkey.Key // nil: no proof, the ops that need none
	used   bool         // one request per connection (PROTOCOL.md lifecycle)
	native bool         // true when connected to the explicit native endpoint
	answered int64
}

// Answered is how many bytes of answers this connection read, so a caller that asks a slow verb once more can say what
// held it instead of only how long it waited.
func (c *Client) Answered() int64 { return c.answered }

// Dial connects and completes the version-floor handshake. Each phase —
// connect, hello round trip, then each Call — gets its own deadline of
// `timeout` (PROTOCOL.md: per-phase deadlines, a slow hello does not eat
// the call budget).
func Dial(sockPath string, timeout time.Duration) (*Client, error) {
	return dial(sockPath, timeout, nil)
}

func DialKey(sockPath string, timeout time.Duration, key *seatkey.Key) (*Client, error) {
	return dial(sockPath, timeout, key)
}

func dial(sockPath string, timeout time.Duration, key *seatkey.Key) (*Client, error) {
	if sockPath == "" {
		return nil, errors.New("no fleetd socket path (set FLEETD_SOCK)")
	}
	conn, err := dialUnix(net.Dialer{Timeout: timeout}, sockPath)
	if err != nil {
		e := &DialError{Path: sockPath, Err: fmt.Errorf("dial %s: %w", sockPath, err)}
		e.said = sync.OnceValue(e.words) // asked once, however often it is printed
		return nil, e
	}
	c := &Client{conn: conn, path: sockPath, key: key}
	if err := c.handshake(timeout); err != nil {
		conn.Close()
		return nil, &DialError{Path: sockPath, Err: err, Hello: true}
	}
	return c, nil
}

// DialError marks a primary-socket connect or hello failure, before any request
// could have been sent. TransportDrop is on the other side of that boundary.
type DialError struct {
	Path  string
	Err   error
	Hello bool // the socket accepted the connect, but the hello failed
	said  func() string
}

func (e *DialError) Error() string {
	if e.said == nil {
		return e.words()
	}
	return e.said()
}
func (e *DialError) Unwrap() error { return e.Err }

// IsDialError recognizes the pre-request marker through error wrappers.
func IsDialError(err error) (*DialError, bool) {
	var dial *DialError
	if errors.As(err, &dial) && !IsTransportDrop(err) && !IsNativePostConnect(err) {
		return dial, true
	}
	return nil, false
}

// AfterRequest drops the marker when a subsequent connection fails but the
// operation already sent a request on an earlier connection.
func AfterRequest(err error) error {
	if dial, ok := err.(*DialError); ok {
		return dial.Err
	}
	return err
}

// sunPathBytes is struct sockaddr_un.sun_path on Linux, terminator included.
const sunPathBytes = 108

func dialUnix(d net.Dialer, sockPath string) (net.Conn, error) {
	return DialUnix(context.Background(), d, sockPath)
}

// DialUnix is dialUnix under a context, for the fabd client (internal/fabd), whose fabd binds the same way.
func DialUnix(ctx context.Context, d net.Dialer, sockPath string) (net.Conn, error) {
	if len(sockPath) < sunPathBytes {
		return d.DialContext(ctx, "unix", sockPath)
	}
	dir, err := os.Open(filepath.Dir(sockPath))
	if err != nil {
		return nil, err
	}
	defer dir.Close()
	return d.DialContext(ctx, "unix", fmt.Sprintf("/proc/self/fd/%d/%s", dir.Fd(), filepath.Base(sockPath)))
}

func (c *Client) handshake(timeout time.Duration) error {
	// Match net.Dialer's zero timeout: clear the deadline, do not expire now.
	deadline := time.Time{}
	if timeout > 0 {
		deadline = time.Now().Add(timeout)
	}
	return c.handshakeUntil(deadline)
}

func (c *Client) handshakeUntil(deadline time.Time) error {
	c.conn.SetDeadline(deadline)
	if err := proto.WriteFrame(c.conn, proto.HelloMsg("")); err != nil {
		return fmt.Errorf("hello write: %w", err)
	}
	var ack proto.HelloAck
	if err := proto.ReadFrame(c.conn, &ack); err != nil {
		return fmt.Errorf("hello read: %w", err)
	}
	c.ack = ack
	if !ack.OK {
		return fmt.Errorf("fleetd refused handshake: %s", proto.Response{Error: ack.Error}.Text())
	}
	if proto.Version < ack.MinProto || proto.Version > ack.MaxProto {
		return fmt.Errorf("proto floor: client v%d outside server [%d,%d] (%s)",
			proto.Version, ack.MinProto, ack.MaxProto, ack.Server)
	}
	return nil
}

// FrontGeneration identifies the release and instance on a single handshaken connection.
type FrontGeneration struct {
	Release    string `json:"release"`
	InstanceID string `json:"instance_id"`
}

// FrontGeneration reads the connected peer's hello, never the install on disk.
// A nil client or a hello without both nonempty strings gives no attribution.
func (c *Client) FrontGeneration() *FrontGeneration {
	if c == nil || len(c.ack.Release) == 0 || len(c.ack.InstanceID) == 0 {
		return nil
	}
	var generation FrontGeneration
	if json.Unmarshal(c.ack.Release, &generation.Release) != nil || generation.Release == "" ||
		json.Unmarshal(c.ack.InstanceID, &generation.InstanceID) != nil || generation.InstanceID == "" {
		return nil
	}
	return &generation
}

// MaxFrameBytes is the largest request body the connected front reads: the max_frame_bytes its hello says
// when that is a whole number inside the protocol's bound, else the protocol's MaxFrameBytes.
func (c *Client) MaxFrameBytes() int {
	if c == nil || len(c.ack.MaxFrameBytes) == 0 {
		return proto.MaxFrameBytes
	}
	var n int64
	if json.Unmarshal(c.ack.MaxFrameBytes, &n) != nil || n <= 0 || n > proto.MaxFrameBytes {
		return proto.MaxFrameBytes
	}
	return int(n)
}

// RequestFrame is the body Call writes for req on this connection: its proof added, encoded by json.Marshal, byte
// for byte what goes on the wire after the length prefix.
func (c *Client) RequestFrame(req proto.Request) ([]byte, error) {
	if c.key != nil {
		req.Auth = &proto.Auth{Key: c.key.Public, Sig: c.key.Sign(c.ack.DomainID, c.ack.Challenge)}
	}
	return json.Marshal(req)
}

// FrameTooLarge is a request Call refused to write: its body passes the front's bound.
type FrameTooLarge struct{ Size, Limit int }

func (e *FrameTooLarge) Error() string {
	return fmt.Sprintf("request of %d bytes passes the %d bytes the front reads (max_frame_bytes); nothing was sent", e.Size, e.Limit)
}

// Call sends one request and reads its response. The deadline covers the
// whole round trip; callers pick it (hook budget ~50ms target, backstop
// seconds). A connection carries the handshake and exactly ONE request —
// the server closes after its response, so a second Call fails fast here
// instead of writing into a dead socket.
func (c *Client) Call(req proto.Request, timeout time.Duration) (proto.Response, error) {
	var resp proto.Response
	if c.used {
		return resp, errors.New("fleetd connection already served its one request")
	}
	c.used = true
	body, err := c.RequestFrame(req)
	if err != nil {
		if c.native {
			return resp, &NativePostConnectError{Err: fmt.Errorf("write: %w", err)}
		}
		return resp, fmt.Errorf("write: %w", err)
	}
	if limit := c.MaxFrameBytes(); len(body) > limit {
		return resp, &FrameTooLarge{Size: len(body), Limit: limit}
	}
	// Match net.Dialer's zero timeout: clear the deadline, do not expire now.
	deadline := time.Time{}
	if timeout > 0 {
		deadline = time.Now().Add(timeout)
	}
	c.conn.SetDeadline(deadline)
	wrapNative := func(err error) error {
		if c.native && err != nil {
			return &NativePostConnectError{Err: err}
		}
		return err
	}
	if err := proto.WriteBody(c.conn, body); err != nil {
		if dropped(err) {
			return resp, wrapNative(&TransportDrop{Phase: "write", Err: err})
		}
		return resp, wrapNative(fmt.Errorf("write: %w", err))
	}
	// The answer is read as its body, not straight into the response: how big it is is what a slow read is judged
	// against (Answered), and ReadFrame is only ReadBody plus the same unmarshal.
	body, rerr := proto.ReadBody(c.conn)
	if rerr == nil {
		rerr = json.Unmarshal(body, &resp)
	}
	if rerr != nil {
		if dropped(rerr) {
			return resp, wrapNative(&TransportDrop{Phase: "read", Err: rerr})
		}
		return resp, wrapNative(fmt.Errorf("read: %w", rerr))
	}
	c.answered += int64(len(body))
	return resp, nil
}

type TransportDrop struct {
	// Phase is where the call was when the connection went: "read" (the request
	// was sent and no answer came) or "write" (it was still going out).
	Phase string
	Err   error
}

// Error names the transport and where the call stood. Callers add the retry
// verdict, which needs to know whether repeating the verb is safe.
func (e *TransportDrop) Error() string {
	if e.Phase == "write" {
		return "the front dropped the connection while the request was being sent (transport failure: " + e.Err.Error() + ")"
	}
	return "the front dropped the connection before answering (transport failure: " + e.Err.Error() + ")"
}

func (e *TransportDrop) Unwrap() error { return e.Err }

// IsTransportDrop says err is a connection the front dropped, never a refusal it
// sent. A refusal and a deadline are the front's own answers and are not drops.
func IsTransportDrop(err error) bool {
	var drop *TransportDrop
	return errors.As(err, &drop)
}

// dropped says err is a connection that went away rather than a frame that
// failed to parse or a deadline that passed: EOF is the peer closing, a reset or
// a broken pipe is one already gone. A deadline is the caller's own answer and
// stays where it was, so the restart-wait logic still reads it (wait.go).
func dropped(err error) bool {
	return errors.Is(err, io.EOF) || errors.Is(err, io.ErrUnexpectedEOF) ||
		errors.Is(err, syscall.ECONNRESET) || errors.Is(err, syscall.EPIPE)
}

// Close releases the connection.
func (c *Client) Close() { c.conn.Close() }

// ServerVersion returns the daemon's self-reported version string.
func (c *Client) ServerVersion() string { return c.ack.Server }

// SplitClientFlags removes --sock/--timeout/--key-file (both "--flag value"
// and "--flag=value" forms, last wins) from anywhere in args and returns them
// with the remaining argv in order. A settings tail is never flag-parsed by a
// client: its own flags (--because, --project, --all, --owner-said) are the
// resident's.
func SplitClientFlags(args []string) (sockPath *string, timeoutMs *int, keyFile *string, argv []string) {
	sockPath, timeoutMs, keyFile, argv, _ = splitClientFlags(args)
	return sockPath, timeoutMs, keyFile, argv
}

// SettingsTail is SplitClientFlags for a `fleet settings` / `fab settings` tail, with the op the tail rides and its
// deadline: set and revert take settings.cli_write; every other tail (none included: a bare `settings` lists every
// key) is a settings.cli_read. With no --timeout the op's client.op_deadline_ms answers (OpDeadlineMs), so a write
// keeps the handler-deadline budget it always had and a raised handler deadline is never cut by the client.
func SettingsTail(args []string) (sockPath, keyFile, op string, timeout time.Duration, argv []string) {
	sockPathP, timeoutMs, keyFileP, argv, timed := splitClientFlags(args)
	op = "settings.cli_read"
	if len(argv) > 0 && (argv[0] == "set" || argv[0] == "revert") {
		op = "settings.cli_write"
	}
	if !timed && *timeoutMs < 0 {
		*timeoutMs = OpDeadlineMs(*sockPathP, op)
	}
	return *sockPathP, *keyFileP, op, time.Duration(*timeoutMs) * time.Millisecond, argv
}

// splitClientFlags is SplitClientFlags, also saying whether a --timeout was given.
func splitClientFlags(args []string) (sockPath *string, timeoutMs *int, keyFile *string, argv []string, timed bool) {
	sockPath = new(string)
	timeoutMs = new(int)
	*timeoutMs = -1 // auto: the op's client.op_deadline_ms (opdeadline.go); an explicit --timeout is >= 0
	keyFile = new(string)
	argv = make([]string, 0, len(args))
	for i := 0; i < len(args); i++ {
		a := args[i]
		name, inline, hasInline := a, "", false
		if j := strings.Index(a, "="); strings.HasPrefix(a, "--") && j > 0 {
			name, inline, hasInline = a[:j], a[j+1:], true
		}
		var dst *string
		switch name {
		case "--sock":
			dst = sockPath
		case "--key-file":
			dst = keyFile
		case "--timeout":
			if hasInline {
				if n, err := strconv.Atoi(inline); err == nil {
					*timeoutMs, timed = n, true
				}
				continue
			}
			if i+1 < len(args) {
				if n, err := strconv.Atoi(args[i+1]); err == nil {
					*timeoutMs, timed = n, true
				}
				i++
			}
			continue
		default:
			argv = append(argv, a)
			continue
		}
		if hasInline {
			*dst = inline
		} else if i+1 < len(args) {
			*dst = args[i+1]
			i++
		}
	}
	return sockPath, timeoutMs, keyFile, argv, timed
}
