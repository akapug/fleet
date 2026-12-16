// Package sock is the client's fleetd transport: dial, handshake, call.
// One connection per call (PROTOCOL.md); unix socket only in v1.
//
// Path resolution FAILS CLOSED on any explicit selection (PROTOCOL.md v1.1):
// $FLEETD_SOCK or $FLEET_HOME/$MELD_HOME each name exactly one candidate and
// an absent socket is an error — never a silent fallthrough to ~/.fleet,
// which would let a staging client reach production fleetd.
package sock

import (
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"strconv"
	"strings"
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
}

// Dial connects and completes the version-floor handshake. Each phase —
// connect, hello round trip, then each Call — gets its own deadline of
// `timeout` (PROTOCOL.md: per-phase deadlines, a slow hello does not eat
// the call budget).
func Dial(sockPath string, timeout time.Duration) (*Client, error) {
	return dial(sockPath, timeout, nil)
}

// DialKey is Dial plus a proof: Call signs this connection's challenge with the
// caller's own key (fleetd/seatauth.py), so a captured proof answers nothing else.
func DialKey(sockPath string, timeout time.Duration, key *seatkey.Key) (*Client, error) {
	return dial(sockPath, timeout, key)
}

func dial(sockPath string, timeout time.Duration, key *seatkey.Key) (*Client, error) {
	if sockPath == "" {
		return nil, errors.New("no fleetd socket path (set FLEETD_SOCK)")
	}
	conn, err := dialUnix(net.Dialer{Timeout: timeout}, sockPath)
	if err != nil {
		return nil, fmt.Errorf("dial %s: %w", sockPath, err)
	}
	c := &Client{conn: conn, path: sockPath, key: key}
	if err := c.handshake(timeout); err != nil {
		conn.Close()
		return nil, err
	}
	return c, nil
}

// sunPathBytes is struct sockaddr_un.sun_path on Linux, terminator included.
const sunPathBytes = 108

// dialUnix connects however long the path: a home's depth must not break the
// client. Past sun_path it goes through a held descriptor on the directory,
// the same spelling fleetd/server.py binds with; the endpoint itself does not
// move, so an absent socket is still a dial error.
func dialUnix(d net.Dialer, sockPath string) (net.Conn, error) {
	if len(sockPath) < sunPathBytes {
		return d.Dial("unix", sockPath)
	}
	dir, err := os.Open(filepath.Dir(sockPath))
	if err != nil {
		return nil, err
	}
	defer dir.Close()
	return d.Dial("unix", fmt.Sprintf("/proc/self/fd/%d/%s", dir.Fd(), filepath.Base(sockPath)))
}

func (c *Client) handshake(timeout time.Duration) error {
	// Match net.Dialer's zero timeout: clear the deadline, do not expire now.
	deadline := time.Time{}
	if timeout > 0 {
		deadline = time.Now().Add(timeout)
	}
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
	if c.key != nil {
		req.Auth = &proto.Auth{Key: c.key.Public, Sig: c.key.Sign(c.ack.DomainID, c.ack.Challenge)}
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
	if err := proto.WriteFrame(c.conn, req); err != nil {
		if dropped(err) {
			return resp, wrapNative(&TransportDrop{Phase: "write", Err: err})
		}
		return resp, wrapNative(fmt.Errorf("write: %w", err))
	}
	if err := proto.ReadFrame(c.conn, &resp); err != nil {
		if dropped(err) {
			return resp, wrapNative(&TransportDrop{Phase: "read", Err: err})
		}
		return resp, wrapNative(fmt.Errorf("read: %w", err))
	}
	return resp, nil
}

// TransportDrop is a call the front ended without an answer: the connection was
// closed, reset or its pipe broken between the request leaving and one frame
// coming back. It is a TRANSPORT failure, not a refusal — the front said nothing
// about the request — and a dropped connection reads exactly like one the front
// refused, so it is named rather than printed as a bare `read: EOF` (task/12265:
// `fleet seat down` read `read: EOF` under hub load, succeeded on retry, and
// nothing could say whether the first try had applied).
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

// WriteDeadlineMs bounds a settings write given no --timeout: fleetd's own handler deadline (fleetd/server.py
// Limits.handler_timeout, 30 s), past which the front itself answers that the outcome is unknown. A write is not
// cancelled when its client stops waiting, so a shorter bound reports a write that lands as a failed one: 11-30 the
// Python front, starved for its first minutes after each restart, took 5.4-7.4 s per settings write; `fab settings set
// release.lag_page_seat` read `i/o timeout` at the read deadline of 2 s and its ledger row says it landed.
const WriteDeadlineMs = 30000

// SettingsTail is SplitClientFlags for a `fleet settings` / `fab settings` tail, with the op the tail rides and its
// deadline: set and revert take settings.cli_write and, with no --timeout, WriteDeadlineMs; every other tail (none
// included: a bare `settings` lists every key) is a settings.cli_read at the read deadline.
func SettingsTail(args []string) (sockPath, keyFile, op string, timeout time.Duration, argv []string) {
	sockPathP, timeoutMs, keyFileP, argv, timed := splitClientFlags(args)
	op = "settings.cli_read"
	if len(argv) > 0 && (argv[0] == "set" || argv[0] == "revert") {
		op = "settings.cli_write"
		if !timed {
			*timeoutMs = WriteDeadlineMs
		}
	}
	return *sockPathP, *keyFileP, op, time.Duration(*timeoutMs) * time.Millisecond, argv
}

// splitClientFlags is SplitClientFlags, also saying whether a --timeout was given.
func splitClientFlags(args []string) (sockPath *string, timeoutMs *int, keyFile *string, argv []string, timed bool) {
	sockPath = new(string)
	timeoutMs = new(int)
	*timeoutMs = 2000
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
