package sock

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
)

const (
	// EnvNativeSock optionally pins the explicit native fleetd-rs Unix socket path.
	// It is a PATH, never a route: whether a call goes native is the live route's.
	EnvNativeSock = "FLEET_NATIVE_SOCK"
	EnvSeatName = "FLEET_CHAT_NAME"
	// defaultNativeSockName is the sibling socket tried next to primarySock when
	// the route sends a call native and FLEET_NATIVE_SOCK is unset.
	defaultNativeSockName = "fleetd-native.sock"
	NativeRouteFile   = "native-route.json"
	NativeRouteFormat = "fleet-native-route/1"
	// maxNativeRouteBytes bounds the read: a route is a few hundred bytes.
	maxNativeRouteBytes = 64 << 10
)

// THE LIVE ROUTE. Which calls try the native socket is not this process's env:
// fleetd resolves seats.native_pilots, fleetd.rust_native_ops and
// fleetd.rust_native_hook_events and publishes the result atomically to
// <dir of primarySock>/native-route.json, and every call reads it here. A flip
// or a rollback is one setting, effective on the next call, with no relaunch.
// A missing, unreadable or garbled file is OFF (the primary socket), whatever
// a launch env said; a valid file wins over any env. This package only reads.
type nativeRoute struct {
	allPilots bool
	pilots    map[string]bool
	ops       []string
	events    []string
	// write is the optional "write" key: the write families (an op, or a dotted
	// prefix: "identity" is every identity.*) fleetd-rs writes instead of Python.
	// Not pilot-scoped: one family has one writer, whichever seat calls. Only
	// callers that read this route follow it (callOp does; callBefore and the
	// Python-side clients do not), so a family flips once all of its callers do.
	write []string
	opsPilots map[string]map[string]bool
}

// writes reports whether the route sends op's writes to fleetd-rs: a listed
// family names op itself or a dotted prefix of it.
func (r *nativeRoute) writes(op string) bool {
	if r == nil || transportOps[op] {
		return false
	}
	for _, family := range r.write {
		family = strings.TrimSpace(family)
		if family != "" && (op == family || strings.HasPrefix(op, family+".")) {
			return true
		}
	}
	return false
}

// seatlessPythonOps are the listed reads a caller with no seat name keeps on
// the primary (Python) socket even under "*". A seatless caller (a systemd unit
// or timer, a bare shell, the scoreboard smoke) still proves a key, a unit's
// enrolled key or the owner's, and the native front places it by that key as
// Python does, so a read whose answer is the key's identity answers the same on
// either front. These answers are the SEAT's instead:
//   - hook, hook.policy: the decision (guards, injection, the turn's rungs) is
//     the seat the hook line speaks for, rendered at launch as FLEET_CHAT_NAME;
//     a harness with none is not a seat the native hook engine graduated on.
var seatlessPythonOps = map[string]bool{"hook": true, "hook.policy": true}

// onOp reports whether the route sends this caller's `op` native. "*" names
// every caller, a seatless one too (less seatlessPythonOps); a named list names
// only those seats, and a caller with no seat name is none of them. When
// `ops_pilots` carries an entry for `op`, ONLY the seats listed there route it
// native, overriding the fleet-wide `pilots` / `ops` lists, and a seatless
// caller only when the entry is "*".
func (r *nativeRoute) onOp(op string) bool {
	if r == nil {
		return false
	}
	op = canonicalNativeOp(op)
	seat := strings.TrimSpace(os.Getenv(EnvSeatName))
	if seat == "" && seatlessPythonOps[op] {
		return false
	}
	if seats, ok := r.opsPilots[op]; ok {
		return seats["*"] || (seat != "" && seats[seat])
	}
	if !isNativeOp(op, r.ops) {
		return false
	}
	return r.allPilots || (seat != "" && r.pilots[seat])
}

// routeCache holds the last parse per path, keyed on the file's identity
// (os.SameFile: device and inode, which an atomic rename changes), mtime and
// size, so a long-lived caller re-reads only on change.
var routeCache struct {
	sync.Mutex
	path  string
	info  os.FileInfo
	route *nativeRoute
}

func liveRoute(primarySock string) *nativeRoute {
	if primarySock == "" {
		return nil
	}
	path := filepath.Join(filepath.Dir(primarySock), NativeRouteFile)
	info, err := os.Stat(path)
	if err != nil || !info.Mode().IsRegular() {
		return nil
	}
	routeCache.Lock()
	defer routeCache.Unlock()
	if held := routeCache.info; held != nil && routeCache.path == path && os.SameFile(held, info) &&
		held.ModTime().Equal(info.ModTime()) && held.Size() == info.Size() {
		return routeCache.route
	}
	route := readRoute(path)
	routeCache.path, routeCache.info, routeCache.route = path, info, route
	return route
}

func readRoute(path string) *nativeRoute {
	f, err := os.Open(path)
	if err != nil {
		return nil
	}
	defer f.Close()
	data, err := io.ReadAll(io.LimitReader(f, maxNativeRouteBytes+1))
	if err != nil || len(data) > maxNativeRouteBytes {
		return nil
	}
	return parseRoute(data)
}

func parseRoute(data []byte) *nativeRoute {
	var doc struct {
		Format     *string              `json:"format"`
		Generation *int64               `json:"generation"`
		Pilots     json.RawMessage      `json:"pilots"`
		Ops        *[]string            `json:"ops"`
		Events     *[]string            `json:"events"`
		Write      *[]string            `json:"write"`
		OpsPilots  *map[string][]string `json:"ops_pilots"`
	}
	dec := json.NewDecoder(bytes.NewReader(data))
	dec.DisallowUnknownFields()
	if err := dec.Decode(&doc); err != nil {
		return nil
	}
	// One document and nothing after it: a trailing value or byte (`{...}}`) is a garbled file, not this route.
	if _, err := dec.Token(); err != io.EOF {
		return nil
	}
	if doc.Format == nil || *doc.Format != NativeRouteFormat || doc.Generation == nil || doc.Ops == nil || doc.Events == nil {
		return nil
	}
	if *doc.Generation <= 0 {
		return nil
	}
	route := &nativeRoute{ops: *doc.Ops, events: *doc.Events}
	if doc.Write != nil {
		route.write = *doc.Write
	}
	if doc.OpsPilots != nil {
		if *doc.OpsPilots == nil {
			return nil
		}
		route.opsPilots = make(map[string]map[string]bool, len(*doc.OpsPilots))
		for rawOp, seats := range *doc.OpsPilots {
			op := strings.TrimSpace(rawOp)
			if op == "" || seats == nil {
				return nil
			}
			canon := canonicalNativeOp(op)
			set := route.opsPilots[canon]
			if set == nil {
				set = make(map[string]bool, len(seats))
				route.opsPilots[canon] = set
			}
			for _, seat := range seats {
				if s := strings.TrimSpace(seat); s != "" {
					set[s] = true
				}
			}
		}
	}
	var star string
	var named []string
	switch {
	case json.Unmarshal(doc.Pilots, &star) == nil:
		if star != "*" {
			return nil
		}
		route.allPilots = true
	case json.Unmarshal(doc.Pilots, &named) == nil && named != nil:
		route.pilots = make(map[string]bool, len(named))
		for _, seat := range named {
			route.pilots[strings.TrimSpace(seat)] = true
		}
	default:
		return nil
	}
	return route
}


// transportOps are never a write family: a hook routes by its events, and the
// rest are the transport's own verbs.
var transportOps = map[string]bool{"hook": true, "hook.policy": true, "hello": true, "page.next": true, "ping": true}

func canonicalNativeOp(op string) string {
	if op == "hook.policy" {
		return "hook"
	}
	return op
}

// NativePostConnectError marks a failure that happened AFTER connecting to the
// explicit native endpoint (handshake, write, or read). Outer retry loops MUST
// treat it as terminal and never retry or re-select the primary/alias socket.
type NativePostConnectError struct {
	Err error
}

func (e *NativePostConnectError) Error() string { return e.Err.Error() }
func (e *NativePostConnectError) Unwrap() error { return e.Err }

// IsNativePostConnect reports whether err occurred after connecting to the
// explicit native endpoint.
func IsNativePostConnect(err error) bool {
	var post *NativePostConnectError
	return errors.As(err, &post)
}

// ResolveNative returns the native Unix socket path to try first for `op`, or ""
// when the live route is off for this caller, `op` is outside the Phase 1
// read-only allowlist, or `op` is not in the route's ops. An op whose write
// family the route lists goes native for every caller, whatever the pilots.
func ResolveNative(primarySock, op string) string {
	return resolveNative(primarySock, op, liveRoute(primarySock))
}

func resolveNative(primarySock, op string, route *nativeRoute) string {
	op = strings.TrimSpace(op)
	if op == "" {
		return ""
	}
	if !route.writes(op) && (!phase1NativeReadOps[op] || !route.onOp(op)) {
		return ""
	}
	nativeSock := strings.TrimSpace(os.Getenv(EnvNativeSock))
	if nativeSock == "" {
		if primarySock == "" {
			return ""
		}
		nativeSock = filepath.Join(filepath.Dir(primarySock), defaultNativeSockName)
	}
	if nativeSock == primarySock {
		return ""
	}
	return nativeSock
}

func isNativeOp(op string, ops []string) bool {
	want := canonicalNativeOp(op)
	for _, part := range ops {
		if canonicalNativeOp(strings.TrimSpace(part)) == want {
			return true
		}
	}
	return false
}

// isNativeSocketUnavailable returns true ONLY for pre-byte dial errors that
// prove no native listener is available at the path (absent or refused).
// Permission, path-shape (ENOTDIR), timeout, and other configuration errors
// return directly to the caller instead of silently falling back.
func isNativeSocketUnavailable(err error) bool {
	return os.IsNotExist(err) ||
		errors.Is(err, syscall.ENOENT) ||
		errors.Is(err, syscall.ECONNREFUSED)
}

// DialForOp dials the native endpoint first when `op` is in phase1NativeReadOps
// and in the live route's ops, falling back to `primarySock` ONLY if
// dialing the native socket fails before any bytes are written with an
// unavailable-socket error. Once connected to the native socket, handshake or
// call errors are wrapped in NativePostConnectError and never fall back.
func DialForOp(primarySock, op string, timeout time.Duration) (*Client, error) {
	return dialForOp(primarySock, op, timeout, nil)
}

// DialKeyForOp is DialForOp with a seat key for authenticated ops.
func DialKeyForOp(primarySock, op string, timeout time.Duration, key *seatkey.Key) (*Client, error) {
	return dialForOp(primarySock, op, timeout, key)
}

func dialForOp(primarySock, op string, timeout time.Duration, key *seatkey.Key) (*Client, error) {
	if nativeSock := ResolveNative(primarySock, op); nativeSock != "" {
		conn, err := dialUnix(net.Dialer{Timeout: timeout}, nativeSock)
		if err == nil {
			// Connected to native endpoint: past the pre-byte boundary, NEVER fall back.
			c := &Client{conn: conn, path: nativeSock, key: key, native: true}
			if err := c.handshake(timeout); err != nil {
				conn.Close()
				return nil, &NativePostConnectError{Err: err}
			}
			return c, nil
		}
		if !isNativeSocketUnavailable(err) {
			return nil, fmt.Errorf("dial native %s: %w", nativeSock, err)
		}
		// Pre-byte unavailable native socket (ENOENT/ECONNREFUSED): fall back to primary.
	}
	return dial(primarySock, timeout, key)
}

// ResolveNativeHook returns the native Unix socket path to try first for a
// `hook` call with `event`, or "" unless BOTH `hook`/`hook.policy` is in the
// live route's ops AND `event` is explicitly listed in its events. A vendor
// CLI's spelling of an event (`agy:Stop`, `devin:Stop`, Cursor's `stop`) lists
// as the fleet event its adapter serves it as, so a routed base event routes
// the vendor's call too; an unrecognized spelling keeps its own words and can
// never borrow a routed base's decision.
func ResolveNativeHook(primarySock, event string) string {
	event = strings.TrimSpace(event)
	route := liveRoute(primarySock)
	if event == "" || route == nil || !isListed(nativeRouteEvent(event), route.events) {
		return ""
	}
	return resolveNative(primarySock, "hook", route)
}

// vendorHookEvents is the event name a vendor CLI's hook line carries -> the
// fleet event fleetd's adapter serves it as: agy.py's EVENTS, devin.py's
// EVENTS and cursor.py's EVENTS (the same tables cmd/fleet/cursor.go keeps for
// the client's own miss path). agy:PreInvocation is absent on purpose: agy's
// adapter decides its fleet event per call (agy.route), so it keeps its own
// words and stays on the primary route even when UserPromptSubmit is routed.
var vendorHookEvents = map[string]string{
	"agy:SessionStart": "SessionStart",
	"agy:PreToolUse":   "PreToolUse",
	"agy:PostToolUse":  "PostToolUse",
	"agy:Stop":         "Stop",
	"devin:SessionStart":     "SessionStart",
	"devin:UserPromptSubmit": "UserPromptSubmit",
	"devin:PreToolUse":       "PreToolUse",
	"devin:PostToolUse":      "PostToolUse",
	"devin:Stop":             "Stop",
	"devin:SubagentStop":     "SubagentStop",
	"devin:PreCompact":       "PreCompact",
	"devin:PostCompact":      "PostCompact",
	"devin:SessionEnd":       "SessionEnd",
	// opencode:<Event>, from fleet's plugin (fleetd-hooks adapters.rs VENDOR_EVENT_SPELLINGS)
	"opencode:PreToolUse":   "PreToolUse",
	"opencode:SessionStart": "SessionStart",
	"preToolUse":         "PreToolUse",
	"postToolUse":        "PostToolUse",
	"beforeSubmitPrompt": "UserPromptSubmit",
	"stop":               "Stop",
	"preCompact":         "PreCompact",
	"sessionStart":       "SessionStart",
	"sessionEnd":         "SessionEnd",
	"subagentStop":       "SubagentStop",
}

// nativeRouteEvent is the fleet event name the live route's events list uses
// for `event`: a vendor adapter's spelling maps to its base event; anything
// else is already the name the route lists, so an unknown vendor spelling
// returns itself and stays unrouted.
func nativeRouteEvent(event string) string {
	if base, ok := vendorHookEvents[event]; ok {
		return base
	}
	return event
}

func isListed(target string, words []string) bool {
	for _, part := range words {
		if strings.TrimSpace(part) == target {
			return true
		}
	}
	return false
}

// DialWaitForHook tries the explicit native endpoint first ONLY when `hook` is
// in the live route's ops AND `event` is explicitly listed in its events, falling back to DialWait on `primarySock` ONLY on
// pre-byte unavailable-socket errors (ENOENT/ECONNREFUSED). Non-native hook
// events dial `primarySock` directly with zero extra hop.
func DialWaitForHook(primarySock, event string, hello, patience, step time.Duration, mayWait func() bool) (*Client, time.Duration, int, error) {
	if nativeSock := ResolveNativeHook(primarySock, event); nativeSock != "" {
		return dialWaitNative(primarySock, nativeSock, hello, patience, step, mayWait)
	}
	return DialWait(primarySock, hello, patience, step, mayWait)
}

// DialWaitForOp tries the explicit native endpoint first when `op` is in
// phase1NativeReadOps and in the live route's ops, falling back to
// DialWait on `primarySock` ONLY on pre-byte unavailable-socket errors
// (ENOENT/ECONNREFUSED). Once connected to the native socket, handshake
// failures return NativePostConnectError immediately without retrying or
// falling back.
func DialWaitForOp(primarySock, op string, hello, patience, step time.Duration, mayWait func() bool) (*Client, time.Duration, int, error) {
	if nativeSock := ResolveNative(primarySock, op); nativeSock != "" {
		return dialWaitNative(primarySock, nativeSock, hello, patience, step, mayWait)
	}
	return DialWait(primarySock, hello, patience, step, mayWait)
}

func dialWaitNative(primarySock, nativeSock string, hello, patience, step time.Duration, mayWait func() bool) (*Client, time.Duration, int, error) {
	tryHello := hello
	if patience > 0 && tryHello > patience {
		tryHello = patience
	}
	conn, err := dialUnix(net.Dialer{Timeout: tryHello}, nativeSock)
	if err == nil {
		// Connected to native endpoint: past the pre-byte boundary, NEVER fall back.
		c := &Client{conn: conn, path: nativeSock, native: true}
		if err := c.handshake(tryHello); err != nil {
			conn.Close()
			return nil, 0, 1, &NativePostConnectError{Err: err}
		}
		return c, 0, 1, nil
	}
	if !isNativeSocketUnavailable(err) {
		return nil, 0, 1, fmt.Errorf("dial native %s: %w", nativeSock, err)
	}
	// Pre-byte unavailable native socket (ENOENT/ECONNREFUSED): fall back to primary.
	return DialWait(primarySock, hello, patience, step, mayWait)
}

// DialNativeOnly dials `nativeSock` directly without ever falling back to the
// primary socket. Used to redial a claim-bearing native hook call with the same
// attempt id after a post-send transport drop or read timeout.
func DialNativeOnly(nativeSock string, hello time.Duration) (*Client, error) {
	conn, err := dialUnix(net.Dialer{Timeout: hello}, nativeSock)
	if err != nil {
		return nil, err
	}
	c := &Client{conn: conn, path: nativeSock, native: true}
	if err := c.handshake(hello); err != nil {
		conn.Close()
		return nil, &NativePostConnectError{Err: err}
	}
	return c, nil
}

// Path returns the Unix socket path this client connected to.
func (c *Client) Path() string { return c.path }

// IsNative reports whether this client connected to the explicit native endpoint.
func (c *Client) IsNative() bool { return c.native }

// IsNativeZeroSideEffectRefusal reports whether a native-endpoint ok:false
// response is a typed zero-side-effect refusal proving no hook rung executed
// (`op_not_native`, or `hook_unavailable` with detail `not_moved:...`).
// Only these responses may safely retry once on the primary socket (preserving
// the caller's own FD and SO_PEERCRED); all other post-connect errors remain terminal.
func IsNativeZeroSideEffectRefusal(errCode, detail string) bool {
	return IsNativeZeroSideEffectResponse(proto.Response{Error: errCode, Detail: detail})
}

// IsNativeZeroSideEffectResponse is IsNativeZeroSideEffectRefusal on a Response.
func IsNativeZeroSideEffectResponse(resp proto.Response) bool {
	return resp.Error == "op_not_native" ||
		(resp.Error == "hook_unavailable" && strings.HasPrefix(resp.Detail, "not_moved:"))
}

// IsFrontUnready reports whether a native-endpoint ok:false answer is the
// Rust front's word that its Python front cannot take this call's deferral
// yet (`hook_unavailable` with detail `front_unready:<why>`: down, starting,
// stopping or warming; rust/crates/fleetd-hooks/src/policy.rs settle_unready).
// Like a not_moved refusal it proves no rung's effect committed, so the same
// request may be asked of the native socket again; the Rust front re-reads the
// Python front's phase on each ask and hands the call back (not_moved) once
// that front can take it.
func IsFrontUnready(errCode, detail string) bool {
	return IsFrontUnreadyResponse(proto.Response{Error: errCode, Detail: detail})
}

// IsFrontUnreadyResponse is IsFrontUnready on a Response.
func IsFrontUnreadyResponse(resp proto.Response) bool {
	return resp.Error == "hook_unavailable" && strings.HasPrefix(resp.Detail, "front_unready:")
}

// nativeUndecidedIdentity is every refusal by which the native front says it
// could not place the caller: its identity snapshot is not confirmed against
// the Python front's generation, has fallen behind it, or does not hold the
// caller's key (a seat enrolled since its last reload reads as unknown there).
// None of them is a verdict on the caller, so none is the answer.
var nativeUndecidedIdentity = map[string]bool{
	"identity_snapshot_unconfirmed": true,
	"identity_snapshot_stale":       true,
	"authentication_required":       true,
}

// IsNativeDeferral reports whether a native-endpoint ok:false answer to a
// routed read decided nothing, so the read belongs to the Python front: a
// zero-side-effect refusal, or a refusal that names the caller's identity as
// undecided. Each is answered before any handler runs (a routed write family's
// commit-time recheck included), so asking again can double no write.
func IsNativeDeferral(errCode, detail string) bool {
	return nativeUndecidedIdentity[errCode] || IsNativeZeroSideEffectRefusal(errCode, detail)
}

// IsNativeDeferralResponse is IsNativeDeferral on a Response.
func IsNativeDeferralResponse(resp proto.Response) bool {
	return resp.Error == "identity_snapshot_unconfirmed" ||
		resp.Error == "identity_snapshot_stale" ||
		resp.Error == "authentication_required" ||
		IsNativeZeroSideEffectResponse(resp)
}

// CallOrDefer is Call (CallPaged when out is set) for a client DialKeyForOp
// returned, with the native front's deferral honored: when the native front
// answers a refusal IsNativeDeferral names, the same request is asked ONCE of
// primarySock with the same key, inside what is left of timeout, and that
// answer is the answer. The native front answers only what it can decide; an
// unreadable key or an unplaced seat is Python's to decide, never a refusal of
// its own and never an allow.
// capacityDeferral reports whether a native op_not_native answer deferred because the native front
// was saturated or slow rather than because the op is unrouted.
func capacityDeferral(resp proto.Response) bool {
	return resp.Error == "op_not_native" &&
		(strings.HasPrefix(resp.Detail, "saturated:") || strings.HasPrefix(resp.Detail, "slow:"))
}

// deferralTaker reports whether the Python primary can take a native deferral: true when there is
// no serve-phase record, or when a live writer published phase "ready". Down (dead writer),
// starting, and stopping have no taker.
func deferralTaker(primarySock string) bool {
	rec, ok := readPhase(primarySock)
	if !ok {
		return true
	}
	return rec.live() && rec.Phase == phaseReady
}

func (c *Client) CallOrDefer(primarySock string, req proto.Request, timeout time.Duration, out io.Writer) (proto.Response, error) {
	call := func(cl *Client, within time.Duration) (proto.Response, error) {
		if out != nil {
			return cl.CallPaged(req, within, out)
		}
		return cl.Call(req, within)
	}
	began := time.Now()
	resp, err := call(c, timeout)
	if err != nil || resp.OK || !c.native || !IsNativeDeferralResponse(resp) {
		return resp, err
	}
	remaining := func() time.Duration {
		if timeout <= 0 {
			return 0
		}
		return timeout - time.Since(began)
	}
	// A capacity deferral while the Python front cannot take it (down, starting, or stopping) is
	// asked of the native front again on DialWait's doubling pause inside the caller's deadline;
	// its last answer stands if the deadline runs out, and no dial or call runs with a spent budget.
	const maxDeferStep = 100 * time.Millisecond
	sleep := firstStep
	for timeout > 0 && capacityDeferral(resp) && !deferralTaker(primarySock) {
		left := remaining()
		if left < 2*sleep {
			return resp, nil
		}
		time.Sleep(sleep)
		sleep = min(sleep*2, maxDeferStep)
		left = remaining()
		if left <= 0 {
			return resp, nil
		}
		if deferralTaker(primarySock) {
			break
		}
		next, derr := dial(c.Path(), left, c.key)
		if derr != nil {
			return resp, nil
		}
		callLeft := remaining()
		if callLeft <= 0 {
			next.Close()
			return resp, nil
		}
		last := resp
		nextResp, cerr := call(next, callLeft)
		next.Close()
		if cerr != nil {
			return last, nil
		}
		resp = nextResp
		if resp.OK || !IsNativeDeferralResponse(resp) {
			return resp, nil
		}
	}
	// Zero is no deadline, as in Call; a positive budget spent before or during the primary's dial
	// and hello leaves the native refusal standing rather than passing a spent or reused deadline.
	left := timeout
	if timeout > 0 {
		if left = remaining(); left <= 0 {
			return resp, nil
		}
	}
	primary, err := dial(primarySock, left, c.key)
	if err != nil {
		return proto.Response{}, AfterRequest(err)
	}
	defer primary.Close()
	callLeft := timeout
	if timeout > 0 {
		if callLeft = remaining(); callLeft <= 0 {
			return resp, nil
		}
	}
	return call(primary, callLeft)
}
