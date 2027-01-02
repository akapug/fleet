// fleetc — the compiled fleet client (staging skeleton, PLAN step 3/4).
//
//	verbs: version | ping | hook | session-whoami | settings-get |
//	settings-get-many | settings-version | settings-set | settings-revert |
//	settings-snapshot | settings-effective | settings-explain |
//	settings-stamped | events-append | events-tail | chat read |
//	settings <the old `fleet settings` tail>
//
// hook reads the harness hook JSON on stdin, sends it to fleetd as a
// versioned socket call, and prints the returned action verbatim. A front
// that gives no answer inside the deadline (restarting, cold, full) is
// UNREAD: exit 0 and one line saying fleet's state was not read, never a pane
// error (`unread`). Any other NO ANSWER (a body that crashed, a root no fleetd
// served) prints nothing on stdout and exits 1 — a non-blocking error on the
// harness; exit 2 with empty stdout is a documented REFUSAL and a miss
// must never block (client/PROTOCOL.md), save for the always-hold denials
// fleetd published as data beforehand (holds.go). A rendered hook names the wrapper
// behind `--`, and then a NO ANSWER that is not a spent deadline hands the call
// to it instead (resume.go), so a miss costs its guard nothing. A native call
// that already attempted its request is the exception: its claim may already be
// durable, so a transport error is loud and never replays the payload to Python.
//
// The domain verbs are thin op-forwarders onto fleetd's authenticated
// settings.*/events.*/session.*/identity.* handlers: each sends one Request and
// prints the response's data as JSON. Each proves the caller's own key
// (--key-file or $FLEETD_KEY_FILE, a fleet <seat>.json) on its connection;
// there is no unauthenticated bypass — no key or a refusal exits 2.
package main

import (
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"flag"
	"fmt"
	"io"
	"maps"
	mathrand "math/rand/v2"
	"os"
	"os/signal"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync/atomic"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/hookcount"
	"github.com/akapug/fleet/client/internal/ownkey"
	_ "github.com/akapug/fleet/client/internal/procs" // size this short-lived process before main
	"github.com/akapug/fleet/client/internal/projectmap"
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
)

// productVersion is the release this client ships in. scripts/build-kept-fleet stamps it with -X from rust/Cargo.toml's
// workspace version, the one fleetd --version prints, so fleet --version names the release (0.1.2), not the product line.
var productVersion = "0.1"
var version = "fleetc/" + productVersion

// sourceTree is the git tree of client/ this binary was built from, set by
// scripts/build-fleetc.sh. The release door compares it with the commit it
// mints, so a stale or foreign binary is refused before anything renders it.
var sourceTree = ""

func main() {
	// Run as `fleet` or `fab`, this is a release pair's front (route.go). Run as
	// anything else it is the client it always was, and a table plays no part.
	if base := filepath.Base(os.Args[0]); base == "fleet" || base == "fab" || base == "lab" {
		runRouted(base, os.Args[1:])
		return
	}
	if rootHelp(os.Args[1:]) {
		fmt.Print(clientUsage)
		return
	}
	if len(os.Args) < 2 {
		fmt.Fprint(os.Stderr, clientUsage)
		os.Exit(2)
	}
	ownkey.Take(selfCgroup, os.Args[1:]) // an agent's own key, before any verb reads FLEETD_KEY_FILE
	verb := os.Args[1]
	// A statusLine command: redrawn in every pane, so ahead of everything that reads or dials.
	if verb == "statusline" {
		runStatusline(os.Args[2:])
		return
	}
	if verb == "install-console-url" && len(os.Args) == 2 {
		hostname, _ := os.Hostname()
		fmt.Println(installConsoleURL(filepath.Join(os.Getenv("HOME"), ".fleet", "_global"), hostname))
		return
	}
	if verb == "routes" {
		runRoutes(os.Args[2:])
		return
	}
	if verb == "settings" {
		runSettings(os.Args[2:])
		return
	}
	if verb == "land-intent" || verb == "land-settle" || verb == "land-admit" || verb == "land-admission-check" {
		runLandCustody(verb, os.Args[2:])
		return
	}
	if verb == "map" {
		runProjectMap(os.Args[2:])
		return
	}
	if verb == "agents" {
		runAgentBridge(os.Args[2:])
		return
	}
	if verb == "cli" {
		runCLIVerb(os.Args[2:])
		return
	}
	if verb == "roots" || (verb == "team" && (len(os.Args) < 3 || os.Args[2] != "set")) {
		runProjectState(verb, os.Args[2:])
		return
	}
	if verb == "owner" {
		runOwnerDirect(os.Args[2:])
		return
	}
	if verb == "chat" && len(os.Args) == 2 {
		fmt.Println(chatUsage)
		return
	}
	if verb == "chat" && len(os.Args) > 2 {
		switch os.Args[2] {
		case "join":
			runChatJoin(os.Args[3:])
			return
		case "seat":
			runChatSeat(os.Args[3:])
			return
		case "read":
			runChatRead(os.Args[3:])
			return
		case "pending":
			runChatPending(os.Args[3:])
			return
		case "rooms":
			runChatRooms(os.Args[3:])
			return
		case "post", "reply", "dm":
			runChatPost(os.Args[2], os.Args[3:])
			return
		case "send":
			runChatSend(os.Args[3:])
			return
		case "meld":
			runChatMeld(os.Args[3:])
			return
		case "ack":
			runChatAck(os.Args[3:])
			return
		case "react":
			runChatReact(os.Args[3:])
			return
		case "redact":
			runChatRedact(os.Args[3:])
			return
		case "wait":
			runChatWait(os.Args[3:])
			return
		case "--stdin", "--body-file":
			refuseBodyFlagBeforeVerb(os.Args[2])
		}
	}
	if verb == "pause" {
		runPause(os.Args[2:])
		return
	}
	if isDomainVerb(verb) {
		runDomain(verb, os.Args[2:])
		return
	}
	fs := flag.NewFlagSet(verb, flag.ExitOnError)
	sockPath := fs.String("sock", "", "fleetd socket path (default: resolve)")
	timeoutMs := fs.Int("timeout", -1, "per-call deadline ms (default: the op's client.op_deadline_ms)")
	helloMs := fs.Int("hello", 0, "hook: connect and hello deadline ms (default: --timeout)")
	event := fs.String("event", "", "hook event name override")
	pinsDir := fs.String("pins", "", "hook: per-seat pin links directory (default: estate front-seats)")
	wait := fs.Bool("wait", false, "hook: wait beside the session for the seat's messages (hook_wait.go); ends with 75 when one is there")
	lost := fs.String("lost", "", "hook: fleetc-hook sent this call and got no answer it could use; judge it by this code, ask nothing")
	fs.Parse(os.Args[2:])

	path := *sockPath
	if path == "" && verb != "hook" {
		path = sock.Resolve()
	}
	switch verb {
	case "version":
		fmt.Println(version)
	case "source-tree":
		fmt.Println(sourceTree)
	case "ping":
		timeout := time.Duration(opTimeoutMs(path, "ping", *timeoutMs)) * time.Millisecond
		c, err := sock.Dial(path, timeout)
		if err != nil {
			fmt.Fprintln(os.Stderr, "fleetc:", err)
			os.Exit(2)
		}
		defer c.Close()
		resp, err := c.Call(proto.Request{Op: "ping"}, timeout)
		if err != nil || !resp.OK {
			fmt.Fprintln(os.Stderr, "fleetc:", firstErr(err, resp.Text()))
			os.Exit(2)
		}
		fmt.Printf("%s server=%s\n", version, c.ServerVersion())
	case "hook":
		if *wait {
			runHookWait(*sockPath)
			return
		}
		sockResolved, timeout, hello, stopWait := resolveHookDefaults(*sockPath, *timeoutMs, *helloMs, *event)
		followHookPin(*pinsDir, sockResolved, timeout, hello, stopWait, *event, *lost, fs.Args())
		runHook(sockResolved, timeout, hello, stopWait, *event, *lost, fs.Args())
	default:
		fmt.Fprintln(os.Stderr, "fleetc: unknown verb", verb)
		os.Exit(2)
	}
}

// refuseBodyFlagBeforeVerb answers a body flag typed before the chat verb, which was read as `chat read` and told
// about read's flags. Both fronts call it: the routed `fleet` and the client run by any other name.
func refuseBodyFlagBeforeVerb(name string) {
	fmt.Fprintf(os.Stderr, "fleet chat: %s goes after the verb, not before it: fleet chat post %s ... (reply and dm too); nothing was sent\n", name, name)
	os.Exit(2)
}

// runProjectMap is an agent read on the existing signed socket, not an anonymous MCP proxy.
func runProjectMap(args []string) { os.Exit(projectmap.Run(args, os.Stdout, os.Stderr)) }

// runHook's tail is the rendered wrapper command behind `--`, empty when there
// is none. hello bounds the connect and the handshake: bodies run in forked
// children, so a healthy fleetd says hello at once whatever they cost, and only
// a hung one spends this. timeout bounds the call itself.
func runHook(path string, timeout, hello, stopWait time.Duration, eventOverride, lost string, tail []string) {
	began := time.Now()
	sock.PlainDials = true
	// NO REFUSAL IS SILENT: every row this call writes says how long it had waited (waited_ms), and every way it can
	// end without an answer writes one.
	hookcount.Begin(began)
	hookSock.begin()
	payload, err := io.ReadAll(os.Stdin)
	if err != nil {
		hookcount.AppendDetail(path, eventOverride, "stdin_failed", err.Error())
		fmt.Fprintln(os.Stderr, "fleetc: stdin:", err)
		os.Exit(2)
	}
	event := eventOverride
	if event == "" {
		var head struct {
			Event string `json:"hook_event_name"`
		}
		if json.Unmarshal(payload, &head) == nil {
			event = head.Event
		}
	}
	// Every row this call writes names the tool it gated, so a reader can tell a Bash call let through from a TaskStop.
	var toolHead struct {
		Tool string `json:"tool_name"`
	}
	if json.Unmarshal(payload, &toolHead) == nil {
		hookcount.Tool(toolHead.Tool)
	}
	// Only a call, not a dial, associates the peer. The signal path can count the miss while a call is still in flight.
	var terminal atomic.Pointer[sock.Client]
	unreadHook := func(why, detail string) {
		unread(path, event, payload, why, detail, began, terminal.Load().FrontGeneration())
	}
	// A caller that gives up first (the harness's own hook timeout signals the client) still leaves its row: the call
	// had no answer, and without this the client died with nothing counted.
	killed := make(chan os.Signal, 1)
	// Fast calls do not need os/signal to start its watcher threads. Zero preserves eager registration.
	armKill := func() { signal.Notify(killed, syscall.SIGTERM, syscall.SIGINT, syscall.SIGHUP) }
	if wait := envMs(killArmEnv, killArmDefault); wait > 0 {
		timer := time.AfterFunc(wait, armKill)
		defer timer.Stop()
	} else {
		armKill()
	}
	go func() {
		s := <-killed
		hookcount.AppendFromFront(path, event, "killed", "the caller stopped the call with "+s.String(), terminal.Load().FrontGeneration())
		fmt.Fprintf(os.Stderr, "fleetc: stopped by %s after %d ms with no answer; counted unanswered\n", s, time.Since(began).Milliseconds())
		exitMiss(event)
	}()
	miss := func(why, detail, line string, allowWrapper bool) {
		if over := hookPayloadOverProtocol(event, payload); over != "" {
			refuseOversizeHook(path, event, over)
		}
		wrapped := len(tail) > 0 && allowWrapper
		carry, fold, owed := "", "", false
		if !wrapped {
			carry, fold, owed = carryOnMiss(path, event, payload)
		}
		detail = joinDetail(detail, fold)
		if owed {
			hookcount.AppendDetail(path, event, carryOwedWhy, fold)
		}
		held, note, corrupt := heldOnMiss(path, event, payload)
		if held != nil {
			if detail != "" {
				detail += "; "
			}
			detail += "held:" + held.Name
		} else if corrupt && note != "" {
			if detail != "" {
				detail += "; "
			}
			detail += note
		}
		hookcount.AppendFromFront(path, event, why, detail, terminal.Load().FrontGeneration())
		if held != nil {
			refuse(event, held.Stderr)
		}
		if corrupt {
			if corruptHoldBlocks(event, payload) {
				refuse(event, fmt.Sprintf("[fleet holds] BLOCKED: %s\n", note))
			}
			hookcount.AppendDetail(path, event, "holds_unreadable", note)
		}
		if wrapped {
			line = fmt.Sprintf("%s; %v", line, resumeCold(payload, tail, began))
		} else if carry != "" {
			// A fold fleetd did not answer still gets the owner's words, the rules and the pointer it published (carry.go).
			// Exit 0, so the harness reads stdout into the fresh context or the summarizer's instructions; the miss stays
			// counted and said on stderr.
			fmt.Print(carry)
			fmt.Fprintln(os.Stderr, "fleetc:", line)
			if note != "" {
				fmt.Fprintln(os.Stderr, "fleetc:", note)
			}
			os.Exit(0)
		}
		fmt.Fprintln(os.Stderr, "fleetc:", line)
		if note != "" {
			fmt.Fprintln(os.Stderr, "fleetc:", note)
		}
		exitMiss(event)
	}
	// A restart of fleetd is seconds without a socket, or seconds in which the
	// socket the service manager holds has no resident behind it and a hello
	// goes unanswered. The first dial is today's: with the socket up and a
	// resident serving, nothing else runs. A dial that failed the way a restart
	// fails waits out the built-in restart wait (3 s, never longer
	// than --timeout) and then answers unread: exit 0, one line saying so, one
	// counter line. The cold wrapper is not started; it would print the same
	// outage. A published hold still refuses. A wait that ran out marks fleetd
	// down (dialDownFile) and, for dialDownHold, later calls fail at once
	// instead of each spending the wait on a daemon that is not restarting but
	// gone — unless the front itself says it is starting, which the wait reads
	// as a reason to wait (sock.Starting).
	//
	// A start the front declares gets the caller's whole --timeout, not the
	// restart wait: a flip's gap is the old resident's stop plus the new one's
	// start before it accepts, measured at 1.2-9 s live, and a hook queued in
	// that backlog is a call that was coming, not an outage. It is still bounded
	// by the caller's own deadline, and DialWait now keeps each attempt inside
	// it, so the call never outlives the caller's patience.
	// fleetc-hook sent this call and got no ok (rust/crates/fleetc-hook): it may have been evaluated, so it is judged
	// here as a call of this client's own would be, holds and rows included, and never asked again.
	if lost != "" {
		detail := "asked by fleetc-hook"
		if word := os.Getenv(hookLostEnv); word != "" {
			detail += ": " + word
		}
		if waited, ok := hookWaitedMs(); ok {
			hookcount.Begin(time.Now().Add(-waited))
		}
		// The harness stopped the small client while it waited: the row its own kill handler would have written.
		if lost == "killed" {
			hookcount.AppendFromFront(path, event, "killed", "the caller stopped the call; "+detail, nil)
			exitMiss(event)
		}
		if coldNoAnswer[lost] || lost == "call_failed" {
			unreadHook(lost, detail)
		}
		miss(lost, detail, lost, false)
	}
	patience := restartWait()
	if timeout < patience {
		patience = timeout
	}
	fullHello := hello
	if downRecently(path) && hello > 250*time.Millisecond {
		hello = 250 * time.Millisecond
	}
	mayWait := func() bool { return sock.Starting(path) || sock.ComingBack(path) > 0 || !downRecently(path) }
	c, waited, tries, err := sock.DialWaitForHook(path, event, hello, patience, dialStep(), mayWait)
	if err != nil && !sock.IsNativePostConnect(err) {
		beyond := stopWait
		left := min(max(timeout, beyond)-time.Since(began), sock.ComingBack(path))
		if sock.Starting(path) {
			left = max(left, timeout-waited)
		}
		if left > 0 {
			var again time.Duration
			var more int
			c, again, more, err = sock.DialWaitForHook(path, event, fullHello, left, dialStep(), mayWait)
			waited += again
			tries += more
			timeout += min(beyond, waited)
		}
	}
	if err != nil {
		if tries > 1 || errors.Is(err, os.ErrDeadlineExceeded) {
			markDown(path)
		}
		// A front that is restarting, or that took the dial and said nothing
		// inside the hello deadline (a cold front that already said ready
		// included), is a front whose state this call could not read.
		if sock.Restarting(path, err) || errors.Is(err, os.ErrDeadlineExceeded) {
			unreadHook("dial_failed", "")
		}
		miss("dial_failed", "", err.Error(), true)
	}
	defer c.Close()
	hookSock.dialed(c)
	_ = os.Remove(filepath.Join(sock.StateRoot(path), dialDownFile))
	left := timeout - waited
	if left <= 0 {
		// The wait used the caller's whole patience: there is no time left to
		// send, and a zero deadline here would be no deadline at all.
		c.Close()
		markDown(path)
		unreadHook("dial_failed", "waited out --timeout for the front's start")
	}
	nativeCallAttempted := c.IsNative()
	// One attempt id per hook invocation, carried unchanged on every retry of this call (the native refusal's primary
	// retry included), so the engine keys a SessionStart claim on it (rust/crates/fleetd-hooks/src/claims.rs THE CALL ID).
	var attemptFields map[string]any
	if raw := make([]byte, 16); func() bool { _, rerr := rand.Read(raw); return rerr == nil }() {
		attemptFields = map[string]any{"attempt": hex.EncodeToString(raw)}
	}
	callHook := func(peer *sock.Client, within time.Duration) (proto.Response, error) {
		terminal.Store(peer)
		payload = capHookPayload(path, payload)
		req := proto.Request{Op: "hook", Event: event, Payload: payload, Fields: attemptFields}
		// A request past the peer's frame is never written: a PostToolUse goes on unread, any other event is refused
		// (current_hook_frame_cap.go). Both exit.
		if over := hookFrameOver(req, peer); over != "" {
			peer.Close()
			if outputOnlyEvent(event) {
				unreadHook("payload_too_large", over)
			}
			refuseOversizeHook(path, event, over)
		}
		return peer.Call(req, within)
	}
	// An older front refuses `attempt` (unsupported_field) before any rung runs. A connection carries exactly one
	// request (sock.Client.Call), so the call is asked once more without the field on a FRESH dial of the same front.
	dropAttempt := func(resp proto.Response, err error, redial func(time.Duration) (*sock.Client, time.Duration, int, error)) (proto.Response, error) {
		if err != nil || resp.OK || resp.Error != "unsupported_field" || attemptFields == nil {
			return resp, err
		}
		attemptFields = nil
		within := timeout - time.Since(began)
		if within <= 0 {
			return resp, err
		}
		terminal.Store(nil) // the refused request is being replaced, not answered by a failed redial
		c.Close()
		c3, _, _, derr := redial(within)
		if derr != nil {
			return resp, derr
		}
		c = c3
		if within = timeout - time.Since(began); within <= 0 {
			return resp, os.ErrDeadlineExceeded
		}
		return callHook(c, within)
	}
	resp, err := callHook(c, left)
	resp, err = dropAttempt(resp, err, func(within time.Duration) (*sock.Client, time.Duration, int, error) {
		return sock.DialWaitForHook(path, event, fullHello, within, dialStep(), mayWait)
	})
	// On a lost reply (EOF or read timeout) from a claim-bearing native hook call, redial the
	// NATIVE socket with the SAME attempt id until patience runs out so a restarted native front
	// can resume and deliver the committed note once, never falling back to Python.
	if err != nil && c.IsNative() && isClaimBearingHookEvent(event) && attemptFields != nil &&
		(sock.IsTransportDrop(err) || errors.Is(err, os.ErrDeadlineExceeded)) {
		nativePath := c.Path()
		deadline := began.Add(patience)
		if end := began.Add(timeout); end.Before(deadline) {
			deadline = end
		}
		for time.Now().Before(deadline) {
			c.Close()
			step := dialStep()
			if rem := time.Until(deadline); rem <= 0 {
				break
			} else if step > rem {
				step = rem
			}
			time.Sleep(step)
			rem := timeout - time.Since(began)
			if rem <= 0 {
				err = os.ErrDeadlineExceeded
				break
			}
			tryHello := fullHello
			if rem < tryHello {
				tryHello = rem
			}
			cNext, derr := sock.DialNativeOnly(nativePath, tryHello)
			if derr != nil {
				continue
			}
			c = cNext
			callLeft := timeout - time.Since(began)
			if callLeft <= 0 {
				err = os.ErrDeadlineExceeded
				break
			}
			resp, err = callHook(c, callLeft)
			if err == nil || !(sock.IsTransportDrop(err) || errors.Is(err, os.ErrDeadlineExceeded)) {
				break
			}
		}
	}
	var unreadyWaited time.Duration
	if err == nil && !resp.OK && c.IsNative() && sock.IsFrontUnreadyResponse(resp) {
		nativePath := c.Path()
		waitFrom := time.Now()
		step := unreadyStep()
		// Each retry pauses one step and is sent only while a whole step is still left to hear its answer: a call sent
		// into the last milliseconds of the caller's bound is one no front can answer in time.
		for timeout-time.Since(began) >= 2*step {
			c.Close()
			time.Sleep(step)
			tryHello := fullHello
			if rem := timeout - time.Since(began); rem < tryHello {
				tryHello = rem
			}
			cNext, derr := sock.DialNativeOnly(nativePath, tryHello)
			if derr != nil {
				continue
			}
			c = cNext
			callLeft := timeout - time.Since(began)
			// The two-step admission holds after the retry's hello too: a slow hello that leaves less
			// than one whole step sends no call, so the last front_unready answer stands inside the bound.
			if callLeft < step {
				break
			}
			last := resp
			lastPeer := terminal.Load()
			resp, err = callHook(c, callLeft)
			if err != nil {
				// A retry that brought no answer changes nothing: the front's last word, front_unready, stands, and the call is
				// unread as that, with its wait. Nothing is handed on either way.
				resp, err = last, nil
				terminal.Store(lastPeer) // the restored response belongs to the previous peer
				break
			}
			if resp.OK || !sock.IsFrontUnreadyResponse(resp) {
				break
			}
		}
		unreadyWaited = time.Since(waitFrom)
		if err == nil && !resp.OK && sock.IsFrontUnreadyResponse(resp) {
			resp.Detail = fmt.Sprintf("%s; waited %dms for the Python front", resp.Detail, unreadyWaited.Milliseconds())
		}
	}
	if err == nil && !resp.OK && c.IsNative() && sock.IsNativeZeroSideEffectResponse(resp) {
		// Typed zero-side-effect refusal from the native endpoint (e.g. op_not_native
		// or hook_unavailable not_moved:*): retry the exact same hook request ONCE on
		// primarySock so the caller's own FD and SO_PEERCRED reach Python's guard.
		terminal.Store(nil) // the native refusal is not the peer of the primary attempt
		hookSock.handBack(handbackReason(resp))
		c.Close()
		retryLeft := timeout - time.Since(began)
		if retryLeft <= 0 {
			markDown(path)
			unreadHook("dial_failed", "waited out --timeout after native refusal")
		}
		retryPatience := patience
		if retryLeft < retryPatience {
			retryPatience = retryLeft
		}
		c2, w2, t2, derr := sock.DialWait(path, fullHello, retryPatience, dialStep(), mayWait)
		waited += w2
		tries += t2
		if derr != nil && sock.Starting(path) {
			if left2 := timeout - time.Since(began); left2 > 0 {
				var again time.Duration
				var more int
				c2, again, more, derr = sock.DialWait(path, fullHello, left2, dialStep(), mayWait)
				waited += again
				tries += more
			}
		}
		if derr != nil {
			if tries > 1 || errors.Is(derr, os.ErrDeadlineExceeded) {
				markDown(path)
			}
			if sock.Restarting(path, derr) || errors.Is(derr, os.ErrDeadlineExceeded) {
				unreadHook("dial_failed", "")
			}
			miss("dial_failed", "", derr.Error(), true)
		}
		defer c2.Close()
		hookSock.dialed(c2)
		callLeft := timeout - time.Since(began)
		if callLeft <= 0 {
			c2.Close()
			markDown(path)
			unreadHook("dial_failed", "waited out --timeout for the front's start")
		}
		c = c2
		resp, err = callHook(c, callLeft)
		resp, err = dropAttempt(resp, err, func(within time.Duration) (*sock.Client, time.Duration, int, error) {
			return sock.DialWait(path, fullHello, within, dialStep(), mayWait)
		})
	}
	// A typed not_moved response proves only that its native call was not
	// moved. Preserve that attempt across the primary retry, so a lost retry
	// answer cannot hand the same payload to yet another consumer.
	replayBlocked := nativeCallAttempted || c.IsNative()
	hookSock.dialed(c)
	// Retry only a failed worker spawn or the two admission sheds in
	// fleetd-hooks/duty.rs. Evaluation itself can return hook_unavailable
	// or hook_deadline after recording usage. An attempt id deduplicates
	// settlement, not that work, and older fronts may have dropped it.
	shed := resp.Error == "work_saturated" || (resp.Error == "hook_unavailable" &&
		(resp.Detail == "over the in-flight limit" || resp.Detail == "the hook queue is full"))
	if err == nil && !resp.OK && shed {
		// Ask only the endpoint that refused, within the original budget.
		servedNative, servedPath := c.IsNative(), c.Path()
		c.Close()
		if within := timeout - time.Since(began); within > coldRetryFloor {
			var nc *sock.Client
			var nerr error
			if servedNative {
				tryHello := fullHello
				if within < tryHello {
					tryHello = within
				}
				nc, nerr = sock.DialNativeOnly(servedPath, tryHello)
			} else {
				var w time.Duration
				var t int
				nc, w, t, nerr = sock.DialWait(path, fullHello, within, dialStep(), mayWait)
				waited += w
				tries += t
			}
			if nerr == nil {
				hookSock.dialed(nc)
				c = nc
				if callLeft := timeout - time.Since(began); callLeft > 0 {
					resp, err = callHook(c, callLeft)
					resp, err = dropAttempt(resp, err, func(within time.Duration) (*sock.Client, time.Duration, int, error) {
						if servedNative {
							tryHello := fullHello
							if within < tryHello {
								tryHello = within
							}
							nc2, derr := sock.DialNativeOnly(servedPath, tryHello)
							return nc2, 0, 0, derr
						}
						return sock.DialWait(path, fullHello, within, dialStep(), mayWait)
					})
				}
			}
		}
	}
	if err != nil {
		c.Close()
		if replayBlocked {
			unreadHook("transport_failed", fmt.Sprintf("native call attempted, nothing handed on, after %d ms: %v",
				time.Since(began).Milliseconds(), err))
		}
		if len(tail) == 0 {
			unreadHook("call_failed", err.Error())
		}
		miss("call_failed", "", err.Error(), true)
	}
	if !resp.OK {
		code := resp.Error
		msg := code
		if msg == "" {
			msg = "server returned ok:false"
		}
		c.Close()
		// A rendered wrapper behind `--` still takes a call the front had no
		// room for (resume.go); a deadline never starts it, it is spent.
		if coldNoAnswer[msg] && (len(tail) == 0 || msg == "hook_deadline" || msg == "handler_deadline") {
			unreadHook(code, resp.Detail)
		}
		miss(code, resp.Detail, msg, !replayBlocked) // hookcount.AppendFromFront counts the code and keeps the detail; the line stays code-only
	}
	// ok:true is an ANSWER — action verbatim on stdout, the body's own
	// stderr when it wrote any, and the body's exit status when the
	// handler sent one (0 or 2; absent = 0). A gate denial arrives here
	// as exit:2 — an ANSWER, never a miss, so the counter stays silent.
	fmt.Print(resp.Action)
	if resp.Stderr != "" {
		fmt.Fprint(os.Stderr, resp.Stderr)
	}
	// An answer that waited says so once. On exit 0 the harness keeps stderr
	// out of the error path; a gate denial's stderr is the denial's own text
	// and stays byte-exact.
	if waited > 0 && (resp.Exit == nil || *resp.Exit == 0) {
		fmt.Fprintf(os.Stderr, "fleetc: fleetd answered after %dms waiting for its socket (%d tries)\n", waited.Milliseconds(), tries)
	}
	if unreadyWaited > 0 && (resp.Exit == nil || *resp.Exit == 0) {
		fmt.Fprintf(os.Stderr, "fleetc: answered after %dms waiting for the Python front's restart\n", unreadyWaited.Milliseconds())
	}
	tellOrca(payload, resp.Action)
	if resp.Exit != nil {
		os.Exit(*resp.Exit)
	}
}

// coldNoAnswer is every ok:false a front sends when it could not answer this
// call in time or had no room for it: a body past its deadline, a handler past
// the server's, a full hook queue or an event it does not serve, a work pool
// with no free thread. None says anything about the call, so each is unread.
// hook_failed (a body that crashed) is a defect and stays the loud miss.
var coldNoAnswer = map[string]bool{
	"hook_deadline":    true,
	"handler_deadline": true,
	"hook_unavailable": true,
	"work_saturated":   true,
}

// coldRetryFloor is the least of the caller's --timeout that must remain before a cold
// no-answer is asked once more: under it the retry's own dial and body would spend the
// whole budget and read as the same unread it already was.
const coldRetryFloor = time.Second

var contextEvents = map[string]bool{"UserPromptSubmit": true}

// unread is the answer to a front that did not answer inside the deadline: it
// is counted (why and detail go to hooks-unanswered.jsonl), it exits 0, and it
// says on one line that fleet's state was not read this call, so the call goes
// on and nobody mistakes the silence for a healthy fleet. The line names no
// code; the counter keeps it. A published hold still exits 2 with the hold's
// own stderr; corrupt/unreadable holds.json also fails closed (exit 2) so
// holds cannot be bypassed via malformed data.
func unread(path, event string, payload []byte, why, detail string, began time.Time, front *sock.FrontGeneration) {
	if over := hookPayloadOverProtocol(event, payload); over != "" {
		refuseOversizeHook(path, event, over)
	}
	carry, fold, owed := carryOnMiss(path, event, payload)
	detail = joinDetail(detail, fold)
	if owed {
		hookcount.AppendDetail(path, event, carryOwedWhy, fold)
	}
	held, note, corrupt := heldOnMiss(path, event, payload)
	if held != nil {
		if detail != "" {
			detail += "; "
		}
		detail += "held:" + held.Name
		hookcount.AppendFromFront(path, event, why, detail, front)
		refuse(event, held.Stderr)
	}
	if note != "" {
		if detail != "" {
			detail += "; "
		}
		detail += note
	}
	hookcount.AppendFromFront(path, event, why, detail, front)
	if corrupt {
		if corruptHoldBlocks(event, payload) {
			refuse(event, fmt.Sprintf("[fleet holds] BLOCKED: %s\n", note))
		}
		hookcount.AppendDetail(path, event, "holds_unreadable", note)
	}
	line := fmt.Sprintf("%s: fleetd gave %s no answer in %d ms; the call went on without fleet's checks",
		unreadWord, unreadName(event), time.Since(began).Milliseconds())
	if contextEvents[event] {
		fmt.Printf("[fleet] %s\n", line)
	}
	// A fold fleetd did not answer still gets the owner's words, the rules and the pointer it published (carry.go).
	fmt.Print(carry)
	fmt.Fprintln(os.Stderr, "fleetc:", line)
	os.Exit(0)
}

// joinDetail adds a note to a counter row's detail.
func joinDetail(detail, note string) string {
	if note == "" {
		return detail
	}
	if detail == "" {
		return note
	}
	return detail + "; " + note
}

// unreadWord opens every unread line, the phrase a reader or a test finds it by.
const unreadWord = "fleet state unread"

// unreadName is the event the unread line names, or "this call" for a payload
// that named none.
func unreadName(event string) string {
	if event == "" {
		return "this call"
	}
	return event
}

// Settings for the dial wait. They live in the client's environment because
// they matter exactly when fleetd, which serves every other setting, is gone.
const (
	// dialStepEnv caps one backoff sleep, in ms (default dialStepDefault).
	dialStepEnv     = "FLEET_HOOK_DIAL_STEP_MS"
	dialStepDefault = 100 * time.Millisecond
	// dialDownEnv is how long, in ms, a wait that ran out keeps later calls
	// from waiting (default dialDownHold); 0 turns the hold off.
	dialDownEnv  = "FLEET_HOOK_DIAL_DOWN_MS"
	dialDownHold = 30 * time.Second
	// dialDownFile sits in the state root beside hooks-unanswered.jsonl;
	// its mtime is when the last wait ran out.
	dialDownFile = "hooks-dial-down"
	// restartWaitEnv overrides restartWaitDefault (3 s), in ms. The client
	// reads it from the environment because fleetd is the thing that is down.
	restartWaitEnv     = "FLEET_HOOK_RESTART_WAIT_MS"
	restartWaitDefault = 3 * time.Second
	// stopWaitEnv is what the harness's timeout for this row leaves beside the
	// call's own patience and hello, in ms (rust fleetd-seats seathooks.rs): how
	// long the call may wait for a server that was stopped on purpose or starts.
	stopWaitEnv = "FLEET_HOOK_STOP_WAIT_MS"
	// unreadyStepEnv is the pause, in ms, between asks of the native socket
	// while it answers front_unready (default unreadyStepDefault).
	unreadyStepEnv     = "FLEET_HOOK_UNREADY_STEP_MS"
	unreadyStepDefault = 250 * time.Millisecond

	// killArmEnv is the delay before a hook starts watching for caller signals.
	killArmEnv     = "FLEET_HOOK_KILL_ARM_MS"
	killArmDefault = 250 * time.Millisecond

	hookLostEnv   = "FLEETC_HOOK_LOST"
	hookWaitedEnv = "FLEETC_HOOK_WAITED_MS"
)

// hookWaitedMs is how long the call waited in fleetc-hook before it lost it, or false where the environment says
// nothing (an older fleetc-hook, or a loss that never reached the wire).
func hookWaitedMs() (time.Duration, bool) {
	raw := os.Getenv(hookWaitedEnv)
	if raw == "" {
		return 0, false
	}
	ms, err := strconv.ParseInt(raw, 10, 64)
	if err != nil || ms < 0 {
		return 0, false
	}
	return time.Duration(ms) * time.Millisecond, true
}

func envMs(name string, def time.Duration) time.Duration {
	if raw := os.Getenv(name); raw != "" {
		if n, err := strconv.Atoi(raw); err == nil && n >= 0 {
			return time.Duration(n) * time.Millisecond
		}
	}
	return def
}

func isClaimBearingHookEvent(event string) bool {
	switch event {
	case "SessionStart", "agy:SessionStart", "devin:SessionStart", "sessionStart",
		"UserPromptSubmit", "agy:UserPromptSubmit", "devin:UserPromptSubmit", "beforeSubmitPrompt":
		return true
	default:
		return false
	}
}

func dialStep() time.Duration { return envMs(dialStepEnv, dialStepDefault) }

func restartWait() time.Duration { return envMs(restartWaitEnv, restartWaitDefault) }

// unreadyStep never returns 0: a zero step would ask the native socket in a hot loop.
func unreadyStep() time.Duration {
	if step := envMs(unreadyStepEnv, unreadyStepDefault); step > 0 {
		return step
	}
	return unreadyStepDefault
}

// downRecently is read only on a failed dial, never when the socket is up.
func downRecently(path string) bool {
	hold := envMs(dialDownEnv, dialDownHold)
	if hold <= 0 {
		return false
	}
	info, err := os.Stat(filepath.Join(sock.StateRoot(path), dialDownFile))
	return err == nil && time.Since(info.ModTime()) < hold
}

// markDown touches the down file; any failure is silent, like the counter.
func markDown(path string) {
	sock.MarkDown(path)
}

func chatWaitRearmsResponse(resp proto.Response) bool {
	return resp.Error == "too_many_waits" ||
		resp.Error == "work_saturated" ||
		resp.Error == "authority_lost" ||
		resp.Error == "authority_unconfirmed" ||
		resp.Error == "handler_deadline"
}

func chatWaitTransientRefusal(resp proto.Response) bool {
	return resp.Error == "authentication_required" ||
		resp.Error == "authentication_failed" ||
		resp.Error == "session_busy" ||
		resp.Error == "session_fenced" ||
		resp.Error == "native_binding_unknown" ||
		resp.Error == "internal_error"
}

func firstErr(err error, server string) string {
	if err != nil {
		return err.Error()
	}
	if server != "" {
		return server
	}
	return "call failed"
}

// ------------------------------------------------------------- domain verbs
//
// The authenticated platform-domain verbs are FLAT single-token names —
// `fleetc settings-get KEY`, not `fleetc settings get KEY` — because the
// dispatch above is a switch on argv[1] with one FlagSet per verb, and a
// nested subcommand would need a second parsing layer the v0 verbs never
// had. The mapping to the python CLI's nested surface is deliberate:
// `fleet settings get` -> `fleetc settings-get`, `fleet settings
// get-many`-style batch reads -> `settings-get-many K1,K2,...`, the
// remaining settings.* ops -> `settings-set`/`settings-revert`/
// `settings-snapshot`/`settings-effective`/`settings-explain`/
// `settings-stamped`, and so on. The write verbs forward only the flags
// the caller passed and let fleetd validate — the client parses
// `settings-set --value` as a JSON literal only because the wire needs a
// typed value, never to coerce one.

func isDomainVerb(verb string) bool {
	switch verb {
	case "session-whoami", "settings-get", "settings-get-many",
		"settings-version", "settings-set", "settings-revert",
		"settings-snapshot", "settings-effective", "settings-explain",
		"settings-stamped", "events-append", "events-tail",
		"identity-add", "identity-grant", "identity-reconcile", "identity-revoke",
		"unit":
		return true
	}
	return false
}

func runDomain(verb string, args []string) {
	switch verb {
	case "session-whoami":
		runWhoami(args)
	case "settings-get":
		runSettingsGet(args)
	case "settings-get-many":
		runSettingsGetMany(args)
	case "settings-version":
		runSettingsVersion(args)
	case "settings-set":
		runSettingsSet(args)
	case "settings-revert":
		runSettingsRevert(args)
	case "settings-snapshot":
		runSettingsNoFields(args, "settings-snapshot", "settings.snapshot")
	case "settings-effective":
		runSettingsNoFields(args, "settings-effective", "settings.effective")
	case "settings-stamped":
		runSettingsNoFields(args, "settings-stamped", "settings.stamped")
	case "settings-explain":
		runSettingsExplain(args)
	case "events-append":
		runEventsAppend(args)
	case "events-tail":
		runEventsTail(args)
	case "unit":
		if len(args) < 2 || args[0] != "enrol" {
			fmt.Fprintln(os.Stderr, "usage: fleet unit enrol <unit> [--name N] [--apply]")
			os.Exit(2)
		}
		runUnitEnrol(args[1:])
	case "identity-add":
		runIdentityAdd(args)
	case "identity-grant":
		runIdentityGrant(args)
	case "identity-reconcile":
		runIdentityReconcile(args)
	case "identity-revoke":
		runIdentityRevoke(args)
	}
}

// domainFlags registers the flags every authenticated verb shares:
// --sock/--timeout plus --key-file. Authenticated verbs REQUIRE the
// caller's own key; there is deliberately no --no-auth, and a denied call
// stays denied.
func domainFlags(fs *flag.FlagSet) (sockPath *string, timeoutMs *int, keyFile *string) {
	sockPath = fs.String("sock", "", "fleetd socket path (default: resolve)")
	timeoutMs = fs.Int("timeout", -1, "per-call deadline ms (default: the op's client.op_deadline_ms)")
	keyFile = fs.String("key-file", "",
		"the caller's own <seat>.json (default: $FLEETD_KEY_FILE)")
	return sockPath, timeoutMs, keyFile
}

// setFlags reports which flags the user actually passed, so a verb can
// forward exactly what was typed and let fleetd validate the values —
// an explicitly empty --kind "" reaches the server as "" (a refusal),
// never silently rewritten to the server default.
func setFlags(fs *flag.FlagSet) map[string]bool {
	seen := map[string]bool{}
	fs.Visit(func(f *flag.Flag) { seen[f.Name] = true })
	return seen
}

// noPositional rejects stray arguments on verbs that take none —
// `fleetc settings-version KEY` is a usage error, never a silent ignore.
func noPositional(fs *flag.FlagSet, usage string) {
	if len(fs.Args()) != 0 {
		fmt.Fprintln(os.Stderr, usage)
		os.Exit(2)
	}
}

// positionalArg parses one positional argument for verbs like
// `settings-get KEY`. Go's FlagSet stops at the first non-flag token, so
// `settings-get KEY --sock PATH` leaves "--sock PATH" in Args — Parse is
// called a second time on the remainder so trailing flags still bind,
// and any further positional is a usage error. Visit accumulates across
// both Parse calls, so setFlags keeps working.
func positionalArg(fs *flag.FlagSet, args []string, usage string) string {
	fs.Parse(args)
	rest := fs.Args()
	if len(rest) == 0 {
		fmt.Fprintln(os.Stderr, usage)
		os.Exit(2)
	}
	key := rest[0]
	if len(rest) > 1 {
		fs.Parse(rest[1:])
		if len(fs.Args()) != 0 {
			fmt.Fprintln(os.Stderr, usage)
			os.Exit(2)
		}
	}
	return key
}

// callOp reads the caller's key and runs one authenticated op. --key-file wins,
// else $FLEETD_KEY_FILE, which a seat's launch sets. Nothing here derives a path from
// the socket: falling through to the admin's key in the state root is the shared
// identity this replaces. The owner's terminal gets his own key earlier, in
// runRouted (ownerkey.go), and never an agent's shell. A missing or malformed key fails
// closed BEFORE the dial, so a misconfigured client never reads as a server refusal.
func callOp(sockPath, keyFile string, timeout time.Duration, req proto.Request) (proto.Response, error) {
	return callOpTo(sockPath, keyFile, timeout, req, nil)
}

// callOpTo is callOp for a list read: with out set, an answer past one page is written to out page by page as it arrives,
// and what returns is the rest of it (sock.CallPaged).
func callOpTo(sockPath, keyFile string, timeout time.Duration, req proto.Request, out io.Writer) (proto.Response, error) {
	if req.Op == "settings.cli_read" && keyFile == "" && os.Getenv("FLEETD_KEY_FILE") == "" {
		if sockPath == "" {
			sockPath = sock.Resolve()
		}
		c, err := sock.Dial(sockPath, timeout)
		if err != nil {
			return proto.Response{}, err
		}
		defer c.Close()
		return c.CallOrDefer(sockPath, req, timeout, out)
	}
	sockPath, key, err := callTarget(sockPath, keyFile)
	if err != nil {
		return proto.Response{}, err
	}
	c, err := sock.DialKeyForOp(sockPath, req.Op, timeout, key)
	if err != nil {
		return proto.Response{}, err
	}
	defer c.Close()
	// A native answer that decided nothing (op_not_native: a write family routed before its Rust writer is served, or a
	// caller the native identity snapshot cannot place) goes once to the primary socket: Python writes it, never lost,
	// and Python decides who the caller is (sock.CallOrDefer).
	return c.CallOrDefer(sockPath, req, timeout, out)
}

func callTarget(sockPath, keyFile string) (string, *seatkey.Key, error) {
	if sockPath == "" {
		sockPath = sock.Resolve()
	}
	if sockPath == "" {
		return "", nil, unretried{errors.New("no fleetd socket path (set FLEETD_SOCK)")}
	}
	if keyFile == "" {
		keyFile = os.Getenv("FLEETD_KEY_FILE")
	}
	if keyFile == "" {
		return "", nil, unretried{errors.New("no seat key (pass --key-file or set FLEETD_KEY_FILE)")}
	}
	key, err := seatkey.Load(keyFile)
	if err != nil {
		return "", nil, unretried{err}
	}
	return sockPath, key, nil
}

// callAndPrint is the shared tail of every domain verb: one authenticated
// round trip, then data verbatim as JSON on stdout. Transport failure and
// ok:false share the ping contract — one stderr line, exit 2, empty
// stdout — so a refused call is indistinguishable from a dead daemon,
// which is the fail-closed shape the ops were designed under.
func callAndPrint(sockPath, keyFile string, timeoutMs int, req proto.Request) {
	timeoutMs = opTimeoutMs(sockPath, req.Op, timeoutMs)
	timeout := time.Duration(timeoutMs) * time.Millisecond
	resp, err := callOp(sockPath, keyFile, timeout, req)
	if err != nil {
		fmt.Fprintln(os.Stderr, formatOpError(req, err))
		os.Exit(2)
	}
	if !resp.OK {
		fmt.Fprintln(os.Stderr, formatOpRefusal(req, resp))
		os.Exit(2)
	}
	if len(resp.Data) > 0 {
		fmt.Println(string(resp.Data))
	}
}

func eventAppendRetryHint(req proto.Request) string {
	key, ok := req.Fields["key"].(string)
	if req.Op != "events.append" || !ok || len(key) == 0 || len(key) > 256 {
		return ""
	}
	// Only echo a key safe to copy literally into a shell command; these are
	// the operation-key characters accepted by both event writers.
	for i, r := range key {
		if (r >= '0' && r <= '9') || (r >= 'A' && r <= 'Z') || (r >= 'a' && r <= 'z') ||
			(i > 0 && strings.ContainsRune("_.:/-", r)) {
			continue
		}
		return ""
	}
	return "; if retrying the same event, use --key " + key
}

func formatOpRefusal(req proto.Request, resp proto.Response) string {
	hint := ""
	if resp.Error == "handler_deadline" || resp.Error == "backend_outcome_unknown" {
		hint = eventAppendRetryHint(req)
	}
	return "fleetc: " + resp.Text() + hint
}

// formatOpError renders a transport/client error loudly. When a native op fails
// AFTER connecting (lost reply, dropped socket, or read deadline), CallOrDefer
// never falls back to Python because the native side may already have committed
// the write; name that loudly and surface any idempotency key for safe retry.
func formatOpError(req proto.Request, err error) string {
	hint := eventAppendRetryHint(req)
	if sock.IsNativePostConnect(err) {
		return fmt.Sprintf("fleetc: native op %s lost reply after connect (%v); NOT retried on primary — outcome unknown (may already be committed)%s", req.Op, err, hint)
	}
	// A write routed directly or deferred to the primary can also lose its
	// reply. Preserve the key without claiming that a preconnection error committed.
	return fmt.Sprintf("fleetc: %v%s", err, hint)
}

func runWhoami(args []string) {
	fs := flag.NewFlagSet("session-whoami", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	envSeat := fs.String("env-seat", "",
		"claimed seat name (echoed by fleetd; seat attestation is the authenticator's job)")
	fs.Parse(args)
	noPositional(fs,
		"usage: fleetc session-whoami [--env-seat NAME] [--sock PATH] [--timeout MS] [--key-file PATH]")
	fields := map[string]any{}
	if setFlags(fs)["env-seat"] {
		fields["env_seat"] = *envSeat
	}
	callAndPrint(*sockPath, *keyFile, *timeoutMs,
		proto.Request{Op: "session.whoami", Fields: fields})
}

func runSettingsGet(args []string) {
	fs := flag.NewFlagSet("settings-get", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	key := positionalArg(fs, args,
		"usage: fleetc settings-get KEY [--sock PATH] [--timeout MS] [--key-file PATH]")
	callAndPrint(*sockPath, *keyFile, *timeoutMs,
		proto.Request{Op: "settings.get",
			Fields: map[string]any{"key": key}})
}

func runSettingsGetMany(args []string) {
	fs := flag.NewFlagSet("settings-get-many", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	list := positionalArg(fs, args,
		"usage: fleetc settings-get-many K1,K2,... [--sock PATH] [--timeout MS] [--key-file PATH]")
	callAndPrint(*sockPath, *keyFile, *timeoutMs,
		proto.Request{Op: "settings.get_many",
			Fields: map[string]any{"keys": strings.Split(list, ",")}})
}

func runSettingsVersion(args []string) {
	fs := flag.NewFlagSet("settings-version", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	fs.Parse(args)
	noPositional(fs,
		"usage: fleetc settings-version [--sock PATH] [--timeout MS] [--key-file PATH]")
	callAndPrint(*sockPath, *keyFile, *timeoutMs,
		proto.Request{Op: "settings.version"})
}

// runSettingsNoFields is the shared shape of the field-less settings ops
// (snapshot, effective, stamped — stamped is fleetd's alias of snapshot):
// one authenticated round trip, no request fields at all.
func runSettingsNoFields(args []string, verb, op string) {
	fs := flag.NewFlagSet(verb, flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	fs.Parse(args)
	noPositional(fs,
		"usage: fleetc "+verb+" [--sock PATH] [--timeout MS] [--key-file PATH]")
	callAndPrint(*sockPath, *keyFile, *timeoutMs,
		proto.Request{Op: op})
}

func runSettingsExplain(args []string) {
	fs := flag.NewFlagSet("settings-explain", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	key := positionalArg(fs, args,
		"usage: fleetc settings-explain KEY [--sock PATH] [--timeout MS] [--key-file PATH]")
	callAndPrint(*sockPath, *keyFile, *timeoutMs,
		proto.Request{Op: "settings.explain",
			Fields: map[string]any{"key": key}})
}

// runSettingsSet forwards settings.set. --value is a JSON LITERAL parsed
// to any JSON value (5, "x" needs '"x"', true, [..], {..}) — the client
// parses it so the wire carries the typed value, and a literal that is not
// JSON is a usage error here, never a coerced string. --because is the
// ledger why the old `fleet settings set --because` law requires; the
// server refuses a blank one. Every field rides only when its flag was
// seen; fleetd validates the rest (key and value are required there,
// expected_version a non-negative int).
func runSettingsSet(args []string) {
	fs := flag.NewFlagSet("settings-set", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	key := fs.String("key", "", "settings key to set")
	valueRaw := fs.String("value", "",
		"value as a JSON literal (e.g. 5, \"x\", true, [1,2], {\"a\":1})")
	because := fs.String("because", "", "why this write happens (required)")
	until := fs.String("until", "", "autofold off deadline (duration or ISO time)")
	empty := fs.Bool("empty", false, "explicitly acknowledge clearing a non-empty override")
	expectedVersion := fs.Int64("expected-version", 0,
		"CAS guard: refuse unless the settings version equals this")
	heldBy, acceptLoss := dutyFlags(fs)
	fs.Parse(args)
	noPositional(fs,
		"usage: fleetc settings-set --key KEY --value JSON --because TEXT [--empty] [--until TIME] [--held-by HOLDER | --accept-loss WHY] [--expected-version N] [--sock PATH] [--timeout MS] [--key-file PATH]")
	seen := setFlags(fs)
	fields := map[string]any{}
	if seen["key"] {
		fields["key"] = *key
	}
	if seen["value"] {
		var v any
		if err := json.Unmarshal([]byte(*valueRaw), &v); err != nil {
			fmt.Fprintln(os.Stderr,
				"fleetc: settings-set --value is not a JSON literal:", err)
			os.Exit(2)
		}
		fields["value"] = v
	}
	if seen["because"] {
		fields["because"] = *because
	}
	if seen["empty"] {
		fields["empty"] = *empty
	}
	if seen["until"] {
		fields["until"] = *until
	}
	if seen["expected-version"] {
		fields["expected_version"] = *expectedVersion
	}
	dutyFields(seen, fields, *heldBy, *acceptLoss)
	callAndPrint(*sockPath, *keyFile, *timeoutMs,
		proto.Request{Op: "settings.set", Fields: fields})
}

// runSettingsRevert forwards settings.revert VERBATIM: --key or --keys
// (comma-separated) or --all or none — fleetd owns the XOR and every value
// check; the client splits the list and sends what was typed. --because is
// the ledger why, required like the old CLI's.
func runSettingsRevert(args []string) {
	fs := flag.NewFlagSet("settings-revert", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	key := fs.String("key", "", "one settings key to revert")
	keys := fs.String("keys", "", "comma-separated settings keys to revert")
	because := fs.String("because", "", "why this revert happens (required)")
	all := fs.Bool("all", false, "revert every override in the file")
	toDefault := fs.Bool("default", false, "the shipped default, not the value set before")
	expectedVersion := fs.Int64("expected-version", 0,
		"CAS guard: refuse unless the settings version equals this")
	heldBy, acceptLoss := dutyFlags(fs)
	fs.Parse(args)
	noPositional(fs,
		"usage: fleetc settings-revert [--key KEY | --keys K1,K2,... | --all] [--default] --because TEXT [--held-by HOLDER | --accept-loss WHY] [--expected-version N] [--sock PATH] [--timeout MS] [--key-file PATH]")
	seen := setFlags(fs)
	fields := map[string]any{}
	if seen["key"] {
		fields["key"] = *key
	}
	if seen["keys"] {
		fields["keys"] = strings.Split(*keys, ",")
	}
	if seen["all"] {
		fields["all"] = *all
	}
	if seen["because"] {
		fields["because"] = *because
	}
	if seen["expected-version"] {
		fields["expected_version"] = *expectedVersion
	}
	if seen["default"] {
		fields["default"] = *toDefault
	}
	dutyFields(seen, fields, *heldBy, *acceptLoss)
	callAndPrint(*sockPath, *keyFile, *timeoutMs,
		proto.Request{Op: "settings.revert", Fields: fields})
}

func dutyFlags(fs *flag.FlagSet) (*string, *string) {
	heldBy := fs.String("held-by", "", "a write leaving a key's duty: the settings key or mechanism that holds it after")
	acceptLoss := fs.String("accept-loss", "", "a write leaving a key's duty: why nothing holding it is accepted")
	return heldBy, acceptLoss
}

// dutyFields carries --held-by and --accept-loss as held_by and accept_loss, each only when its flag was seen.
func dutyFields(seen map[string]bool, fields map[string]any, heldBy, acceptLoss string) {
	if seen["held-by"] {
		fields["held_by"] = heldBy
	}
	if seen["accept-loss"] {
		fields["accept_loss"] = acceptLoss
	}
}

// runSettings is the nested `fleetc settings <tail>` verb — the compiled
// `fleet settings` surface. The whole tail rides to fleetd's
// settings.cli_read/settings.cli_write op as argv and fleetd's ported
// cmd_settings renders the answer; this client only separates its own
// transport flags (--sock/--timeout/--key-file, taken anywhere in argv)
// from the settings tail, prints out[] on stdout and err[] on stderr,
// and exits the returned rc — the old CLI's own exit code, so a caller
// cannot tell the move happened. `set`/`revert` tails go to the mutating
// op; every other tail (including none — bare `fleet settings` lists the
// choices by group) is a read.
func runSettings(args []string) {
	sockPath, keyFile, op, timeout, argv := sock.SettingsTail(args)
	if commandUsage("fleet settings", argv) {
		return
	}
	if op == "settings.cli_read" && len(argv) >= 3 && argv[0] == "get" {
		flagged := false
		for _, a := range argv[1:] {
			if strings.HasPrefix(a, "-") {
				flagged = true
				break
			}
		}
		if !flagged {
			resp, err := callOp(sockPath, keyFile, timeout,
				proto.Request{Op: "settings.get_many", Fields: map[string]any{
					"product": "fleet", "keys": argv[1:]}})
			if err != nil {
				fmt.Fprintln(os.Stderr, "fleetc:", err)
				os.Exit(2)
			}
			if !resp.OK {
				// The detail names the unknown key, so it is printed beside the code.
				fmt.Fprintln(os.Stderr, "fleetc:", resp.Text())
				os.Exit(2)
			}
			var data struct {
				Out []string `json:"out"`
			}
			if err := json.Unmarshal(resp.Data, &data); err != nil {
				fmt.Fprintln(os.Stderr, "fleetc: settings answer:", err)
				os.Exit(2)
			}
			for _, line := range data.Out {
				fmt.Println(line)
			}
			os.Exit(0)
		}
	}
	resp, err := callOp(sockPath, keyFile, timeout,
		proto.Request{Op: op, Fields: map[string]any{
			"product": "fleet", "argv": argv}})
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleetc:", err)
		os.Exit(2)
	}
	if !resp.OK {
		// The detail names what a refused write needs (the capability), so it is printed beside the code.
		fmt.Fprintln(os.Stderr, "fleetc:", resp.Text())
		os.Exit(2)
	}
	var data struct {
		RC  int      `json:"rc"`
		Out []string `json:"out"`
		Err []string `json:"err"`
	}
	if err := json.Unmarshal(resp.Data, &data); err != nil {
		fmt.Fprintln(os.Stderr, "fleetc: settings answer:", err)
		os.Exit(2)
	}
	for _, line := range data.Out {
		fmt.Println(line)
	}
	for _, line := range data.Err {
		fmt.Fprintln(os.Stderr, line)
	}
	if data.RC < 0 || data.RC > 255 {
		data.RC = 2
	}
	os.Exit(data.RC)
}

func runEventsAppend(args []string) {
	fs := flag.NewFlagSet("events-append", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	text := fs.String("text", "", "event text (required)")
	kind := fs.String("kind", "", "event kind (server default: event)")
	target := fs.String("target", "", "event target")
	opKey := fs.String("key", "", "idempotency key (default: random 32-hex request id)")
	fs.Parse(args)
	noPositional(fs,
		"usage: fleetc events-append --text TEXT [--kind K] [--target X] [--key ID] [--sock PATH] [--timeout MS] [--key-file PATH]")
	seen := setFlags(fs)
	if !seen["text"] {
		fmt.Fprintln(os.Stderr,
			"usage: fleetc events-append --text TEXT [--kind K] [--target X] [--key ID] [--sock PATH] [--timeout MS] [--key-file PATH]")
		os.Exit(2)
	}
	reqKey := strings.TrimSpace(*opKey)
	if !seen["key"] {
		var buf [16]byte
		if _, err := rand.Read(buf[:]); err != nil {
			fmt.Fprintln(os.Stderr, "fleetc: generate request key:", err)
			os.Exit(2)
		}
		reqKey = hex.EncodeToString(buf[:])
	}
	fields := map[string]any{"text": *text, "key": reqKey}
	if seen["kind"] {
		fields["kind"] = *kind
	}
	if seen["target"] {
		fields["target"] = *target
	}
	callAndPrint(*sockPath, *keyFile, *timeoutMs,
		proto.Request{Op: "events.append", Fields: fields})
}

func runEventsTail(args []string) {
	fs := flag.NewFlagSet("events-tail", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	n := fs.Int("n", 0, "max rows (server default 20, max 4096)")
	since := fs.Int("since", 0, "byte-offset resume cursor into the current journal")
	fs.Parse(args)
	noPositional(fs,
		"usage: fleetc events-tail [--n N] [--since OFFSET] [--sock PATH] [--timeout MS] [--key-file PATH]")
	seen := setFlags(fs)
	fields := map[string]any{}
	if seen["n"] {
		fields["n"] = *n
	}
	if seen["since"] {
		fields["since"] = *since
	}
	callAndPrint(*sockPath, *keyFile, *timeoutMs,
		proto.Request{Op: "events.tail", Fields: fields})
}

// runChatRead prints a room's rendered rows (chat.read). The lines are fleetd's.
// A fault and any lines the reply frame left off go to stderr, and the rows that
// did read still print. A room with no rows answers one sentence, exit 0.
// chatAnswer is what every chat verb prints: the lines fleetd rendered, its notes on stderr, its exit code. No sentence
// of a refusal lives in this binary.
// chatPosted is a chat.post answer. A stored row's answer names its room; a refusal (fleetd post.Refused) answers its line and
// a non-zero code and names none, so a non-zero code with a room (RECIPIENT DOWN) is a stored row nobody can read yet.
type chatPosted struct {
	chatAnswer
	Room  *string    `json:"room"`
	Wrote *bool      `json:"wrote"`
	Block *chatBlock `json:"block"`
}

func (p chatPosted) refused() bool { return p.RC != 0 && p.Room == nil }

type chatAnswer struct {
	Lines    []string          `json:"lines"`
	Notes    []string          `json:"notes"`
	RC       int               `json:"rc"`
	Fault    *string           `json:"fault"`
	Omitted  int               `json:"omitted"`
	Receipts []json.RawMessage `json:"receipts"`
}

// chatSession is the harness session this process runs under: the names fleet/home.py's session_env_names read in order.
// It picks a delivery cursor of the key's own seat and proves nothing.
func chatSession() string {
	for _, name := range []string{
		"CLAUDE_CODE_SESSION_ID", "CLAUDE_SESSION_ID", "CODEX_SESSION_ID", "MUSE_SESSION_ID",
		"GEMINI_SESSION_ID", "KIMI_SESSION_ID", "DEVIN_SESSION_ID",
	} {
		if v := os.Getenv(name); v != "" {
			return v
		}
	}
	return ""
}

func chatCall(sockPath, keyFile string, timeoutMs int, op string, fields map[string]any, read bool) chatAnswer {
	timeoutMs = opTimeoutMs(sockPath, op, timeoutMs)
	req := proto.Request{Op: op, Fields: fields}
	var resp proto.Response
	var err error
	if read {
		resp, err = chatRetry(sockPath, keyFile, time.Duration(timeoutMs)*time.Millisecond, chatPatience, req)
	} else {
		resp, err = callOp(sockPath, keyFile, time.Duration(timeoutMs)*time.Millisecond, req)
	}
	if err != nil {
		// The new line says "ask again", which only makes sense when the call actually asked and rode out the
		// patience. An error that never asked — a missing socket path or seat key, which callTarget answers as
		// unretried at once — keeps the old line, and a writing verb's own error keeps it too.
		var ur unretried
		if read && !errors.As(err, &ur) {
			fmt.Fprintln(os.Stderr, chatNoAnswerLine(op, err, timeoutMs))
		} else {
			fmt.Fprintln(os.Stderr, "fleetc:", err)
		}
		os.Exit(2)
	}
	if !resp.OK {
		fmt.Fprintln(os.Stderr, "fleetc:", chatRefusal(op, fields, resp))
		os.Exit(2)
	}
	data, err := chatAnswerOf(resp)
	if err != nil {
		fmt.Fprintf(os.Stderr, "fleetc: %s answer: %v\n", op, err)
		os.Exit(2)
	}
	return data
}

// chatNoAnswerLine is the line a chat verb says when its patience ran out and the front never answered: it names the
// way on the row asks for, rather than leaving the bare transport error. A half answer is never printed: the call ends
// here, before any line is read back.
func chatNoAnswerLine(op string, err error, timeoutMs int) string {
	seconds := timeoutMs / 1000
	if seconds <= 0 {
		seconds = 1
	}
	return fmt.Sprintf("fleetc: %s did not answer in %d s; Fleet may be changing its version. Ask again; `fleet ping` says whether it is there (%v)", op, seconds, err)
}

// chatAnswerOf reads a chat answer. An answer that does not parse prints nothing.
func chatAnswerOf(resp proto.Response) (chatAnswer, error) {
	var data chatAnswer
	err := json.Unmarshal(resp.Data, &data)
	return data, err
}

func chatPrint(data chatAnswer) {
	for _, line := range data.Lines {
		fmt.Println(line)
	}
	if data.Omitted > 0 {
		fmt.Fprintf(os.Stderr, "fleet chat: note: %d older lines did not fit one reply; use --last or --since\n", data.Omitted)
	}
	if data.Fault != nil {
		fmt.Fprintf(os.Stderr, "fleet chat: note: the read reported: %s\n", *data.Fault)
	}
	for _, note := range data.Notes {
		fmt.Fprintln(os.Stderr, note)
	}
}

// parseChatReadArgs accepts flags before or after the seat name (`read --dm X --last 3`), and `--dm X`/`--dm=X` as the seat.
func parseChatReadArgs(args []string) (fields map[string]any, sock string, timeoutMs int, keyFile string, deliver bool, errMsg string) {
	fields = map[string]any{"client": chatClientFacts()}
	timeoutMs = -1 // auto: the op's client.op_deadline_ms; an explicit --timeout is >= 0
	valued := map[string]bool{"room": true, "seat": true, "last": true, "limit": true, "since": true, "after": true, "recent": true, "id": true, "seq": true, "offset": true, "artifact": true, "reviewed-tip": true, "output": true, "sock": true, "key-file": true, "timeout": true}
	var positional []string
	dmSeen := false
	for i := 0; i < len(args); i++ {
		word := args[i]
		if !strings.HasPrefix(word, "-") || word == "-" {
			positional = append(positional, word)
			continue
		}
		name, value, hasValue := strings.Cut(strings.TrimLeft(word, "-"), "=")
		if name == "dm" && !hasValue {
			dmSeen = true
			fields["dm"] = true
			if i+1 < len(args) && !strings.HasPrefix(args[i+1], "-") && len(positional) == 0 {
				if _, taken := fields["seat"]; !taken {
					fields["seat"] = args[i+1]
					i++
				}
			}
			continue
		}
		if name == "caught-up" && !hasValue {
			fields["caught_up"] = true
			continue
		}
		if name == "full" || name == "short" || name == "deliver" || name == "dm" || name == "json" {
			switch name {
			case "full", "short", "json":
				fields[name] = true
			case "deliver":
				deliver = true
			case "dm":
				dmSeen = true
				fields["dm"] = true
				if hasValue && value != "" && value != "true" {
					fields["seat"] = value
				}
			}
			continue
		}
		if !valued[name] {
			runFrontsClient()
			// A text search is not a read flag: the verb that does it is `fleet chat search`.
			if name == "grep" || name == "search" || name == "find" {
				return nil, "", 0, "", false, fmt.Sprintf("fleetc: chat read: unknown flag --%s; to search a room's text use `fleet chat search PATTERN --room ROOM`", name)
			}
			known := chatFlags{"dm": false, "caught-up": false, "full": false, "short": false, "deliver": false, "json": false}
			for flagName := range valued {
				known[flagName] = true
			}
			return nil, "", 0, "", false, chatUnknownFlagLine("fleet chat read", word, known)
		}
		if !hasValue {
			if i+1 >= len(args) {
				return nil, "", 0, "", false, fmt.Sprintf("fleetc: chat read: --%s wants a value", name)
			}
			i++
			value = args[i]
		}
		switch name {
		case "sock":
			sock = value
		case "key-file":
			keyFile = value
		case "timeout":
			ms, err := strconv.Atoi(value)
			if err != nil || ms < 0 {
				return nil, "", 0, "", false, fmt.Sprintf("fleetc: chat read: --timeout wants milliseconds, got %q", value)
			}
			timeoutMs = ms
		default:
			fields[name] = value
		}
	}
	if name := fields["output"]; name != nil && name != "" {
		absolute, err := filepath.Abs(name.(string))
		if err != nil {
			return nil, "", 0, "", false, fmt.Sprintf("fleetc: chat read: --output: %v", err)
		}
		fields["output"] = absolute
	}
	if len(positional) > 1 {
		return nil, "", 0, "", false, fmt.Sprintf("fleetc: chat read takes at most one seat name, not %q", positional)
	}
	if len(positional) == 1 {
		// A row id is the row to read, whatever else is said: a seat's name is never one.
		if _, hasID := fields["id"]; !hasID && rowID(positional[0]) {
			fields["id"] = positional[0]
		} else if _, taken := fields["seat"]; taken {
			fields["positional"] = positional[0]
		} else if dmSeen {
			fields["seat"] = positional[0]
		} else {
			fields["positional"] = positional[0]
		}
	}
	if session := chatSession(); session != "" {
		fields["session"] = session
	}
	if _, taken := fields["room"]; !taken {
		if v := os.Getenv("FLEET_CHAT_ROOM"); v != "" {
			if _, isDM := fields["dm"]; !isDM {
				if _, hasSeat := fields["seat"]; !hasSeat && len(positional) == 0 {
					fields["room"] = v
				}
			}
		}
	}
	return fields, sock, timeoutMs, keyFile, deliver, ""
}

// caughtUpRequest is `read --caught-up`'s chat.caught_up fields: one verb for "caught up", the read positions
// moved to now and the answer counting what they passed. It takes --room and nothing a caller typed besides; the
// session is the one parseChatReadArgs read from the runtime's environment for every read, never a flag a caller
// can type, so it rides along.
func caughtUpRequest(fields map[string]any) (map[string]any, string) {
	up := map[string]any{"client": fields["client"]}
	for name, value := range fields {
		switch name {
		case "client", "caught_up":
		case "room", "session":
			up[name] = value
		default:
			return nil, fmt.Sprintf("fleetc: chat read: --caught-up takes only --room, not --%s", name)
		}
	}
	return up, ""
}

func runChatRead(args []string) {
	if commandUsage("fleet chat read", args) {
		return
	}
	fields, sockPath, timeoutMs, keyFile, deliver, errMsg := parseChatReadArgs(args)
	if errMsg != "" {
		fmt.Fprintln(os.Stderr, errMsg)
		os.Exit(2)
	}
	if caught, _ := fields["caught_up"].(bool); caught {
		up, refusal := caughtUpRequest(fields)
		if refusal != "" {
			fmt.Fprintln(os.Stderr, refusal)
			os.Exit(2)
		}
		data := chatCall(sockPath, keyFile, timeoutMs, "chat.caught_up", up, false)
		chatPrint(data)
		os.Exit(data.RC)
	}
	data := chatCall(sockPath, keyFile, timeoutMs, "chat.read", fields, true)
	// A room read prints and delivers nothing, so it does not scan /proc for a pipe filter. A delivering read asks
	// before the first row is printed, while a `head` is still there to be seen (pull_delivery.filtered).
	cut := ""
	if !deliver && len(data.Receipts) > 0 {
		cut = chatFiltered()
	}
	chatPrint(data)
	for _, raw := range data.Receipts {
		var held map[string]any
		if err := json.Unmarshal(raw, &held); err != nil {
			continue
		}
		if session := chatSession(); session != "" {
			held["session"] = session
		}
		if cut != "" {
			held["cut"] = cut
		}
		// A lost call leaves the rows owed, never a cursor past a row nobody saw.
		if done := chatDelivered(sockPath, keyFile, timeoutMs, held); done != nil {
			for _, note := range done {
				fmt.Fprintln(os.Stderr, note)
			}
		}
	}
	os.Exit(data.RC)
}

func chatDelivered(sockPath, keyFile string, timeoutMs int, fields map[string]any) []string {
	timeoutMs = opTimeoutMs(sockPath, "chat.delivered", timeoutMs)
	resp, err := callOp(sockPath, keyFile, time.Duration(timeoutMs)*time.Millisecond, proto.Request{Op: "chat.delivered", Fields: fields})
	if err != nil {
		return []string{"[fleet chat] the rows this read printed stay owed (" + err.Error() + ")"}
	}
	if !resp.OK {
		return []string{"[fleet chat] the rows this read printed stay owed (" + resp.Text() + ")"}
	}
	var data struct {
		Notes []string `json:"notes"`
	}
	if err := json.Unmarshal(resp.Data, &data); err != nil {
		return []string{"[fleet chat] the rows this read printed stay owed (" + err.Error() + ")"}
	}
	return data.Notes
}

func runChatPending(args []string) {
	fs := flag.NewFlagSet("chat pending", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	seat := fs.String("seat", "", "the seat whose rows to list (default: the key's seat)")
	outbound := fs.Bool("outbound", false, "list the rows you sent that are not consumed (default: what you owe, and their count)")
	withdraw := fs.String("withdraw", "", "withdraw one of your own outbound pending rows by id (appends a withdrawn record; keeps the row)")
	expireOlder := fs.String("expire-older", "", "withdraw all of your own outbound pending rows older than DUR (e.g. 30m, 24h, 4d)")
	chatRefuseUnknownFlag("fleet chat pending", transportFlags().with(chatFlags{"seat": true, "outbound": false, "withdraw": true, "expire-older": true}), args)
	fs.Parse(args)
	noPositional(fs, "usage: fleetc chat pending [--seat SEAT] [--outbound] [--withdraw ID | --expire-older DUR] [--sock PATH] [--timeout MS] [--key-file PATH]")
	fields := map[string]any{}
	if *seat != "" {
		fields["seat"] = *seat
	}
	if *outbound {
		fields["outbound"] = true
	}
	if *withdraw != "" {
		fields["withdraw"] = *withdraw
	}
	if *expireOlder != "" {
		fields["expire_older"] = *expireOlder
	}
	if session := chatSession(); session != "" {
		fields["session"] = session
	}
	// chat.pending reads your rows; --withdraw/--expire-older write, so that spelling is not a read.
	data := chatCall(*sockPath, *keyFile, *timeoutMs, "chat.pending", fields, *withdraw == "" && *expireOlder == "")
	chatPrint(data)
	os.Exit(data.RC)
}

func runChatRooms(args []string) {
	fs := flag.NewFlagSet("chat rooms", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	showLast := fs.Bool("show-last", false, "also show each room's last row (default: rooms only)")
	chatRefuseUnknownFlag("fleet chat rooms", transportFlags().with(chatFlags{"show-last": false}), args)
	fs.Parse(args)
	noPositional(fs, "usage: fleetc chat rooms [--show-last] [--sock PATH] [--timeout MS] [--key-file PATH]")
	fields := map[string]any{}
	if *showLast {
		fields["show_last"] = true
	}
	data := chatCall(*sockPath, *keyFile, *timeoutMs, "chat.rooms", fields, true)
	chatPrint(data)
	os.Exit(data.RC)
}

const chatUsage = "usage: fleet chat <verb> [args]\n  read [--room R|--dm [SEAT]] [--last N] [--since N] (read --dm = your inbox)  post [--room R] '<text>'  dm <seat> '<text>' | dm [<seat>] --read [--last N]\n  text with quotes, brackets or more than a line: post --room R <<'EOF', the text on the next lines, EOF alone on the last\n  read --id ID --full --artifact SHA [--reviewed-tip BASE] --output PATH (recover exact bytes, never overwrite)\n  rooms [--show-last]  pending [--withdraw ID|--expire-older DUR]  wait  search <text>  meld ...  ack ...  redact ID --because TEXT\n  example: fleet chat read --room rebuild --last 5\n" +
	askHowTo + "\n" + doneHowTo + "\nEach verb answers --help."

// chatTransport takes the client's own flags off the head of args, wherever they fall among the verb's options, and leaves the rest
// for fleetd, which owns the verb's grammar. It stops where the body begins.
type chatTransport struct {
	sock, keyFile, bodyFile, note string
	timeoutMs                     int
	timed                         bool // --timeout was given: it always wins over the op's setting
	stdin                         bool
	rest                          []string
}

func chatScan(args []string, valued map[string]bool, noteEats bool) chatTransport {
	out := chatTransport{timeoutMs: 2000}
	options := true
	for i := 0; i < len(args); i++ {
		word := args[i]
		if options && word == "--" {
			options = false
			out.rest = append(out.rest, word)
			continue
		}
		if noteEats && word == "--note" {
			out.note = strings.Join(args[i+1:], " ")
			break
		}
		if options {
			switch word {
			case "--sock", "--key-file", "--timeout", "--body-file":
				if i+1 >= len(args) {
					fmt.Fprintf(os.Stderr, "fleet chat: %s wants a value\n", word)
					os.Exit(2)
				}
				i++
				switch word {
				case "--sock":
					out.sock = args[i]
				case "--key-file":
					out.keyFile = args[i]
				case "--body-file":
					out.bodyFile = args[i]
				case "--timeout":
					ms, err := strconv.Atoi(args[i])
					if err != nil || ms < 0 {
						fmt.Fprintf(os.Stderr, "fleet chat: --timeout wants milliseconds, got %q\n", args[i])
						os.Exit(2)
					}
					out.timeoutMs = ms
					out.timed = true
				}
				continue
			case "--stdin":
				out.stdin = true
				continue
			}
			if valued[word] && i+1 < len(args) {
				out.rest = append(out.rest, word, args[i+1])
				i++
				continue
			}
			if !strings.HasPrefix(word, "-") {
				options = false
			}
		}
		out.rest = append(out.rest, word)
	}
	return out
}

func chatKeyPath(keyFile string) string {
	if keyFile != "" {
		return keyFile
	}
	return os.Getenv("FLEETD_KEY_FILE")
}

// unretried is a call that failed before any dial, on what this process was given: no socket path, no seat key. A
// restarting fleetd cannot change it, so chatRetry answers it at once.
type unretried struct{ error }

func (e unretried) Unwrap() error { return e.error }

type frontRefusal struct{ text string }

func (e frontRefusal) Error() string { return e.text }

func frontNoAnswerResponse(resp proto.Response) bool {
	return resp.Error == "" ||
		resp.Error == "not_implemented" ||
		resp.Error == "unsupported_operation" ||
		resp.Error == "op_not_native" ||
		resp.Error == "op_not_bound" ||
		resp.Error == "handler_deadline" ||
		resp.Error == "work_saturated" ||
		resp.Error == "too_many_waits" ||
		resp.Error == "internal_error" ||
		resp.Error == "invalid_handler_response" ||
		resp.Error == "hook_unavailable" ||
		resp.Error == "hook_deadline" ||
		resp.Error == "backend_outcome_unknown" ||
		resp.Error == "page_unread"
}

// frontRefusalErr is a routed handler's error for an ok:false front answer: any refusal the front answered of
// its own is typed frontRefusal so serve() writes no unanswered row; missing routes, deadlines, saturation,
// and service faults keep plain text and stay a route_no_answer row.
func frontRefusalErr(resp proto.Response) error {
	return frontRefusalErrText(resp, resp.Text())
}

// frontRefusalErrText is frontRefusalErr with the handler's own prefix on the printed text.
func frontRefusalErrText(resp proto.Response, text string) error {
	if !frontNoAnswerResponse(resp) {
		return frontRefusal{text: text}
	}
	return errors.New(text)
}

// chatRetry repeats one idempotent call across a restarting fleetd: a connection that fails is not an answer. The call is safe to repeat
// because its id is fixed before the first try.
//
// Every try carries one `attempt`, minted here once per call (PROTOCOL.md "Attempts"): a try this process gave up
// on is still running in fleetd, and fleetd joins a later try to that run instead of starting the write again. A
// fleetd from before attempts refuses the field, and then gets the call once more without it.
func chatRetry(sockPath, keyFile string, timeout, patience time.Duration, req proto.Request) (proto.Response, error) {
	patience = envMs("FLEET_CHAT_RETRY_PATIENCE_MS", patience)
	return chatRetryUntil(sockPath, keyFile, timeout, time.Now().Add(patience), false, req)
}

// jittered is d's second half drawn at random: callers that a saturated front refused together come back apart.
func jittered(d time.Duration) time.Duration {
	if d <= 1 {
		return d
	}
	return d/2 + mathrand.N(d/2+1)
}

// chatRetryUntil asks again, inside its patience, every answer by which a front says the call never started: its
// handler ran past the deadline before it began, or no worker thread was free for it (work_saturated, "nothing
// ran"). Asking again can double nothing; a saturated front is load, never the call's answer. It is chatRetry to
// an absolute deadline; `bounded` also holds every dial, hello and call to it (callBefore): a wait with a cutoff
// owed acknowledges its ring inside that one cutoff, never on a budget of its own.
func chatRetryUntil(sockPath, keyFile string, timeout time.Duration, deadline time.Time, bounded bool, req proto.Request) (proto.Response, error) {
	backoff := envMs("FLEET_CHAT_RETRY_BACKOFF_MS", 100*time.Millisecond)
	fields := make(map[string]any, len(req.Fields)+1)
	for k, v := range req.Fields {
		fields[k] = v
	}
	id := make([]byte, 16)
	if _, err := rand.Read(id); err == nil {
		fields["attempt"] = hex.EncodeToString(id)
	}
	req.Fields = fields
	for {
		var resp proto.Response
		var err error
		if bounded {
			resp, err = callBefore(sockPath, keyFile, timeout, deadline, false, req)
		} else {
			resp, err = callOp(sockPath, keyFile, timeout, req)
		}
		if err == nil && !resp.OK && resp.Error == "unsupported_field" && fields["attempt"] != nil {
			delete(fields, "attempt")
			continue
		}
		if err == nil && resp.Error != "handler_deadline" && resp.Error != "work_saturated" {
			return resp, nil
		}
		var given unretried
		if errors.As(err, &given) || sock.IsNativePostConnect(err) {
			return resp, err
		}
		sleep := jittered(backoff)
		if time.Now().Add(sleep).After(deadline) {
			return resp, err
		}
		time.Sleep(sleep)
		if backoff *= 2; backoff > 2*time.Second {
			backoff = 2 * time.Second
		}
	}
}

// chatNotStored ends a write the front did not store: its last line starts NOT STORED with the front's reason, and
// the exit is non-zero (rc, or 2 for none), so no script reads a refusal as a post. An outcome the client cannot
// know (no answer at all) is not this: it says UNKNOWN, since the row may be on disk.
func chatNotStored(reason string, rc int) {
	if line, _, _ := strings.Cut(strings.TrimSpace(reason), "\n"); line != "" {
		reason = line
	} else {
		reason = "the front refused it and named no reason"
	}
	fmt.Fprintln(os.Stderr, "NOT STORED: "+reason)
	if rc == 0 {
		rc = 2
	}
	os.Exit(rc)
}

// chatRefusedNote is the reason a refused answer gives: its first note, the line its refusal says.
func chatRefusedNote(notes []string) string {
	if len(notes) > 0 {
		return notes[0]
	}
	return ""
}

// chatPatience is how long a post or an ack rides out a restarting fleetd before it says the write's outcome is unknown.
const chatPatience = 30 * time.Second

// chatWaitCall is how long a client lets one wait answer when fleetd's own setting chooses the hold, which fleetd bounds by its handler timeout.
const chatWaitCall = 40 * time.Second

// runChatPost is `fleet chat post|reply|dm`. fleetd builds the row and its bytes, this key signs them, and fleetd appends. The id is minted
// here and kept across retries, so a commit whose answer was lost finds its row.
// runChatSend serves `fleet chat send ROOM TEXT...`, the spelling seats reach for when they mean "send this to the
// room". It is fleet chat post: the call's first word IS the room, so the call goes out as
// `fleet chat post --room ROOM TEXT...`. A call that already names --room keeps it, and a call with no positional word
// (a body on --stdin or --body-file) posts as typed.
func runChatSend(args []string) {
	if commandUsage("fleet chat send", args) {
		return
	}
	valued := chatPostValueFlags
	t := chatScan(args, valued, false)
	rest := t.rest
	if len(rest) > 0 && !strings.HasPrefix(rest[0], "-") && !slices.Contains(rest, "--room") {
		rest = append([]string{"--room", rest[0]}, rest[1:]...)
	}
	passed := []string{}
	if t.sock != "" {
		passed = append(passed, "--sock", t.sock)
	}
	if t.keyFile != "" {
		passed = append(passed, "--key-file", t.keyFile)
	}
	if t.bodyFile != "" {
		passed = append(passed, "--body-file", t.bodyFile)
	}
	if t.stdin {
		passed = append(passed, "--stdin")
	}
	if t.timeoutMs != 2000 {
		passed = append(passed, "--timeout", strconv.Itoa(t.timeoutMs))
	}
	runChatPost("post", append(passed, rest...))
}

var chatPostValueFlags = map[string]bool{
	"--room": true, "--dm": true, "--reply-to": true, "--seat": true, "--idempotency-key": true, "--hold-why": true,
	"--foreign-service": true, "--foreign-channel": true, "--foreign-author": true, "--foreign-id": true, "--foreign-owner": true,
}

// chatPostFields is what a post asks chat.post_prepare, its row id or key apart: the one shape fleetd reads, for the typed
// command and for a post made without one (agentbridge.go). `args` are the words typed after the verb (a dm's are the agent
// alone when `body` holds the text: fleetd refuses a second text beside it).
func chatPostFields(verb string, args []string, body *string) map[string]any {
	fields := map[string]any{"verb": verb, "args": args, "client": chatClientFacts()}
	if v := os.Getenv("FLEET_CHAT_ROOM"); v != "" {
		fields["room"] = v
	}
	if session := chatSession(); session != "" {
		fields["session"] = session
	}
	if body != nil {
		fields["body"] = *body
	}
	chatMeasureShas(fields, args)
	return fields
}

func runChatPost(verb string, args []string) {
	if commandUsage("fleet chat "+verb, args) {
		return
	}
	valued := chatPostValueFlags
	t := chatStdinAfterOperand(chatScan(args, valued, false), verb)
	if len(t.rest) > 0 && t.rest[0] == "--read" || verb == "dm" && slices.Contains(t.rest, "--read") {
		passed := []string{"--sock", t.sock, "--key-file", t.keyFile, "--dm"}
		readValued := map[string]bool{"--last": true, "--limit": true, "--since": true, "--after": true, "--recent": true, "--id": true, "--seat": true}
		var seat string
		for i := 0; i < len(t.rest); i++ {
			word := t.rest[i]
			if word == "--read" {
				continue
			}
			if readValued[word] && i+1 < len(t.rest) {
				if word == "--seat" {
					seat = t.rest[i+1]
				} else {
					passed = append(passed, word, t.rest[i+1])
				}
				i++
				continue
			}
			if word == "--full" || word == "--short" {
				passed = append(passed, word)
				continue
			}
			if !strings.HasPrefix(word, "-") && seat == "" {
				seat = word
			}
		}
		if seat != "" {
			passed = append(passed, "--seat", seat)
		}
		runChatRead(chatDropEmpty(passed))
		return
	}
	t, bodyFileErr := chatBodyFileOperand(t, verb)
	if bodyFileErr != nil {
		fmt.Fprintf(os.Stderr, "fleet chat %s: %v\n", verb, bodyFileErr)
		os.Exit(2)
	}
	var operationKey string
	var keyErr error
	t.rest, operationKey, keyErr = chatPostKey(t.rest, valued)
	if keyErr != nil {
		fmt.Fprintln(os.Stderr, keyErr)
		os.Exit(2)
	}
	var bodyText *string
	if body, given := chatBodyOrExit(t, verb); given {
		bodyText = &body
	}
	fields := chatPostFields(verb, t.rest, bodyText)
	if operationKey != "" {
		fields["key"] = operationKey
	}
	// The row id is minted once per LOGICAL post, not per process: a rerun of the same command after a timeout, an
	// UNKNOWN or a NOT STORED that had in fact stored carries the same id, and the front dedupes it. A keyed post's id
	// comes from its key, so it keeps no intent here.
	var intent chatIntent
	if operationKey == "" {
		var err error
		intent, err = chatIntentFor(chatIntentDigest(verb, t.rest, bodyText, chatKeyPath(t.keyFile), t.sock))
		if intent.id == "" {
			fmt.Fprintln(os.Stderr, "fleetc: no randomness for a row id:", err)
			os.Exit(2)
		}
		if err != nil {
			fmt.Fprintf(os.Stderr, "fleet chat: note: this post's id is not kept for a rerun (%v), so a rerun of it may store it twice\n", err)
		}
		if intent.rerun {
			fmt.Fprintf(os.Stderr, "fleet chat: note: rerun of an unconfirmed post: it keeps row id %s, so it is stored at most once\n", intent.id)
		}
		fields["id"] = intent.id
	} else {
		idBytes := make([]byte, 6)
		if _, err := rand.Read(idBytes); err != nil {
			fmt.Fprintln(os.Stderr, "fleetc: no randomness for a row id:", err)
			os.Exit(2)
		}
		fields["id"] = hex.EncodeToString(idBytes)
	}
	resp, err := chatRetry(t.sock, t.keyFile, t.callTimeout(t.sock, "chat.post_prepare"), chatPatience, proto.Request{Op: "chat.post_prepare", Fields: fields})
	if err != nil {
		chatNotStored("nothing was sent: "+err.Error(), 2)
	}
	if !resp.OK {
		chatNotStored(resp.Text(), 2)
	}
	var prepared struct {
		Row     map[string]any `json:"row"`
		Room    string         `json:"room"`
		Typed   bool           `json:"typed"`
		To      *string        `json:"to"`
		SignHex string         `json:"sign_hex"`
		Notes   []string       `json:"notes"`
		RC      int            `json:"rc"`
		Before  []chatRow      `json:"before"`
	}
	if err := json.Unmarshal(resp.Data, &prepared); err != nil {
		fmt.Fprintln(os.Stderr, "fleetc: chat.post_prepare answer:", err)
		os.Exit(2)
	}
	if prepared.Row != nil {
		fields["id"] = prepared.Row["id"]
	}
	if prepared.Row == nil {
		for _, note := range prepared.Notes {
			fmt.Fprintln(os.Stderr, note)
		}
		if prepared.RC != 0 { // a refusal; a keyed row already on disk answers no row and rc 0, and is stored
			chatNotStored(chatRefusedNote(prepared.Notes), prepared.RC)
		}
		os.Exit(prepared.RC)
	}
	for _, note := range prepared.Notes {
		fmt.Fprintln(os.Stderr, note)
	}
	key, err := seatkey.Load(chatKeyPath(t.keyFile))
	if err != nil {
		chatNotStored(err.Error(), 2)
	}
	body, err := hex.DecodeString(prepared.SignHex)
	if err != nil {
		chatNotStored("chat.post_prepare answered bytes that are not hex", 2)
	}
	sig, err := key.SignRow(body)
	if err != nil {
		chatNotStored(err.Error(), 2)
	}
	for _, row := range prepared.Before {
		chatCommitRow(t, row)
	}
	commit := map[string]any{"row": prepared.Row, "room": prepared.Room, "sig": sig, "typed": prepared.Typed}
	if prepared.To != nil {
		commit["to"] = *prepared.To
	}
	resp, err = chatRetry(t.sock, t.keyFile, t.callTimeout(t.sock, "chat.post"), chatPatience, proto.Request{Op: "chat.post", Fields: commit})
	if err != nil {
		fmt.Fprintf(os.Stderr, "fleetc: row %s: outcome UNKNOWN (not posted, not rejected): %v — rerun the same command: it keeps row id %s, so it is stored at most once\n", fields["id"], err, fields["id"])
		os.Exit(2)
	}
	if !resp.OK {
		chatNotStored(resp.Text(), 2)
	}
	var data chatPosted
	if err := json.Unmarshal(resp.Data, &data); err != nil {
		fmt.Fprintln(os.Stderr, "fleetc: chat.post answer:", err)
		os.Exit(2)
	}
	chatPrint(data.chatAnswer)
	if data.refused() {
		chatNotStored(chatRefusedNote(data.Notes), data.RC)
	}
	intent.stored()
	if intent.rerun && data.Wrote != nil && !*data.Wrote {
		fmt.Fprintf(os.Stderr, "fleet chat: note: row %s was already stored by an earlier run of this post; nothing new was written\n", fields["id"])
	}
	chatForwardBlock(t, data.Block)
	os.Exit(data.RC)
}

// chatDropEmpty drops a flag whose value is empty, so a default stays the default.
func chatDropEmpty(pairs []string) []string {
	var out []string
	for i := 0; i < len(pairs); i++ {
		if strings.HasPrefix(pairs[i], "--") && i+1 < len(pairs) && pairs[i+1] == "" {
			i++
			continue
		}
		out = append(out, pairs[i])
	}
	return out
}

// chatBody is the body from a file or stdin: --body-file, --stdin, or no text on the line with something piped in. A
// stdin that sends no EOF within stdinBodyWait (a harness's open socket) is an error, never a hang.
func chatBody(t chatTransport, verb string) (string, bool, error) {
	if t.bodyFile != "" {
		raw, err := os.ReadFile(t.bodyFile)
		if err != nil {
			return "", false, fmt.Errorf("--body-file: %w", err)
		}
		return string(raw), true, nil
	}
	if !t.stdin && !chatNoText(t.rest, verb) {
		return "", false, nil
	}
	if st, err := os.Stdin.Stat(); err != nil || st.Mode()&os.ModeCharDevice != 0 {
		return "", false, nil
	}
	if st, err := os.Stdin.Stat(); !t.stdin && (err != nil || st.Mode()&(os.ModeNamedPipe|os.ModeType) == 0 && st.Size() == 0) {
		return "", false, nil
	}
	raw, err := readStdinBounded(os.Stdin, stdinBodyWait)
	if err != nil {
		return "", false, err
	}
	return string(raw), len(raw) > 0 || t.stdin, nil
}

// chatBodyOrExit is chatBody for a verb that stops on a body it cannot read.
func chatBodyOrExit(t chatTransport, verb string) (string, bool) {
	body, given, err := chatBody(t, verb)
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleet chat:", err)
		os.Exit(2)
	}
	return body, given
}

func chatStdinBody(t *chatTransport, verb string) {
	if len(t.rest) != 1 || t.rest[0] != "-" {
		return
	}
	t.rest = nil
	t.stdin = true
	st, err := os.Stdin.Stat()
	if err != nil || st.Mode()&os.ModeCharDevice != 0 {
		fmt.Fprintf(os.Stderr, "fleet chat %s: the whole message is only \"-\", so it asks for standard input, and nothing was on it — nothing was sent.\n"+
			"  Give the text as arguments, pipe the body on stdin (`--stdin`), or use <<'EOF' with no text argument.\n", verb)
		os.Exit(2)
	}
	body, given, err := chatBody(*t, verb)
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleet chat:", err)
		os.Exit(2)
	}
	if !given || body == "" {
		fmt.Fprintf(os.Stderr, "fleet chat %s: the whole message is only \"-\", so it asks for standard input, and nothing was on it — nothing was sent.\n"+
			"  Give the text as arguments, pipe the body on stdin (`--stdin`), or use <<'EOF' with no text argument.\n", verb)
		os.Exit(2)
	}
	t.rest = []string{body}
}

func chatStdinAfterOperand(t chatTransport, verb string) chatTransport {
	n := len(t.rest)
	if n > 0 && t.rest[n-1] == "-" && !slices.Contains(t.rest, "--") && chatNoText(t.rest[:n-1], verb) {
		t.rest, t.stdin = t.rest[:n-1], true
		return t
	}
	if n < 2 || t.rest[n-1] != "--stdin" || (verb == "post" && t.rest[0] == "--") {
		return t
	}
	if verb == "post" {
		t.stdin = true
		return t
	}
	if chatNoText(t.rest[:n-1], verb) {
		t.rest, t.stdin = t.rest[:n-1], true
	}
	return t
}

func chatBodyFileOperand(t chatTransport, verb string) (chatTransport, error) {
	if verb == "post" {
		return t, nil
	}
	for i := 0; i < len(t.rest); i++ {
		word := t.rest[i]
		if word == "--" {
			return t, nil // the options ended: every word after it is the body's own, as chatScan left them
		}
		if word != "--body-file" {
			continue
		}
		textBefore := !chatNoText(t.rest[:i], verb)
		textAfter := i+2 < len(t.rest) && !chatNoText(t.rest[i+2:], "post")
		switch {
		case textBefore && textAfter:
			return t, nil // the word sits in the middle of a message: that message, sent as typed
		case textBefore || textAfter:
			return t, fmt.Errorf("REFUSING — both a message and --body-file are present, and choosing either silently discards the other. Send ONE body: drop the text to read the file, or drop --body-file to send the text")
		case i+1 >= len(t.rest):
			return t, fmt.Errorf("--body-file wants a value")
		}
		t.bodyFile, t.rest = t.rest[i+1], append(append([]string{}, t.rest[:i]...), t.rest[i+2:]...)
		return t, nil
	}
	return t, nil
}

// chatNoText says the line ends before a body starts: only flags, and the operand a reply or dm opens with.
func chatNoText(rest []string, verb string) bool {
	skip := 0
	if verb != "post" {
		skip = 1
	}
	words := 0
	for i := 0; i < len(rest); i++ {
		if chatPostValueFlags[rest[i]] || rest[i] == "--relay-owner" {
			i++
			continue
		}
		switch rest[i] {
		case "--measured", "--inferred", "--unverified", "--to-integrator", "--require-recipient", "--clear":
			continue
		}
		words++
	}
	return words <= skip
}

// runChatAck is `fleet chat ack`: the ids and state word go to fleetd as typed, and --note eats the rest of the line.
func runChatAck(args []string) {
	t := chatScan(args, map[string]bool{"--seat": true}, true)
	var words []string
	for i := 0; i < len(t.rest); i++ {
		if t.rest[i] == "--seat" {
			i++
			continue
		}
		words = append(words, t.rest[i])
	}
	fields := map[string]any{"args": words}
	if t.note != "" {
		fields["note"] = t.note
	}
	if session := chatSession(); session != "" {
		fields["session"] = session
	}
	resp, err := chatRetry(t.sock, t.keyFile, t.callTimeout(t.sock, "chat.ack"), chatPatience,
		proto.Request{Op: "chat.ack", Fields: fields})
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleetc:", err)
		os.Exit(2)
	}
	if !resp.OK {
		fmt.Fprintln(os.Stderr, "fleetc:", resp.Text())
		os.Exit(2)
	}
	var data chatAnswer
	if err := json.Unmarshal(resp.Data, &data); err != nil {
		fmt.Fprintln(os.Stderr, "fleetc: chat.ack answer:", err)
		os.Exit(2)
	}
	chatPrint(data)
	os.Exit(data.RC)
}

// parseChatReactArgs extracts transport flags, positional <id> <emoji>, and optional flags for `fleet chat react`.
func parseChatReactArgs(args []string) (chatTransport, map[string]any, error) {
	t := chatTransport{timeoutMs: 2000}
	fields := map[string]any{}
	var pos []string
	valueFlags := map[string]string{
		"--room":  "room",
		"--sha":   "sha",
		"--task":  "task",
		"--reply": "reply",
		"--seat":  "seat",
	}
	takeVal := func(w string, i *int) (string, error) {
		if eq := strings.IndexByte(w, '='); eq > 0 {
			return w[eq+1:], nil
		}
		if *i+1 >= len(args) {
			return "", fmt.Errorf("flag %s requires a value", w)
		}
		*i++
		return args[*i], nil
	}
	for i := 0; i < len(args); i++ {
		w := args[i]
		if w == "--no-ack" {
			fields["no_ack"] = true
			continue
		}
		flagName := w
		if eq := strings.IndexByte(w, '='); eq > 0 {
			flagName = w[:eq]
		}
		switch flagName {
		case "--sock":
			v, err := takeVal(w, &i)
			if err != nil {
				return t, nil, err
			}
			t.sock = v
			continue
		case "--key-file":
			v, err := takeVal(w, &i)
			if err != nil {
				return t, nil, err
			}
			t.keyFile = v
			continue
		case "--timeout":
			v, err := takeVal(w, &i)
			if err != nil {
				return t, nil, err
			}
			ms, err := strconv.Atoi(v)
			if err != nil || ms < 0 {
				return t, nil, fmt.Errorf("--timeout wants milliseconds, got %q", v)
			}
			t.timeoutMs = ms
			t.timed = true
			continue
		}
		if key, ok := valueFlags[flagName]; ok {
			v, err := takeVal(w, &i)
			if err != nil {
				return t, nil, err
			}
			fields[key] = v
			continue
		}
		if strings.HasPrefix(w, "-") {
			return t, nil, fmt.Errorf("unknown flag %s", w)
		}
		pos = append(pos, w)
	}
	if len(pos) != 2 {
		return t, nil, fmt.Errorf("usage: fleet chat react ID EMOJI [--room R] [--no-ack] [--sha SHA] [--task ID] [--reply ROWID] [--seat S]")
	}
	fields["id"] = pos[0]
	fields["emoji"] = pos[1]
	return t, fields, nil
}

// runChatReact is `fleet chat react ID EMOJI`: toggles a reaction on a chat or DM row via chat.react.
func runChatReact(args []string) {
	if commandUsage("fleet chat react", args) {
		return
	}
	t, fields, err := parseChatReactArgs(args)
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleetc:", err)
		os.Exit(2)
	}
	if session := chatSession(); session != "" {
		fields["session"] = session
	}
	resp, err := chatRetry(t.sock, t.keyFile, t.callTimeout(t.sock, "chat.react"), chatPatience,
		proto.Request{Op: "chat.react", Fields: fields})
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleetc:", err)
		os.Exit(2)
	}
	if !resp.OK {
		fmt.Fprintln(os.Stderr, "fleetc:", resp.Text())
		os.Exit(2)
	}
	var data chatAnswer
	if err := json.Unmarshal(resp.Data, &data); err != nil {
		fmt.Fprintln(os.Stderr, "fleetc: chat.react answer:", err)
		os.Exit(2)
	}
	chatPrint(data)
	os.Exit(data.RC)
}

const chatRedactTimeout = 60 * time.Second

// runChatRedact is `fleet chat redact ID --because TEXT`: replaces a row's body with a tombstone across the store,
// delivery queues, caches, indexes, and the durable journal.
func runChatRedact(args []string) {
	if commandUsage("fleet chat redact", args) {
		return
	}
	t := chatScan(args, map[string]bool{"--because": true}, false)
	timeout := t.callTimeout(t.sock, "chat.redact")
	if !t.timed && timeout < chatRedactTimeout {
		timeout = chatRedactTimeout
	}
	fields := map[string]any{"args": t.rest}
	if session := chatSession(); session != "" {
		fields["session"] = session
	}
	resp, err := chatRetry(t.sock, t.keyFile, timeout, chatPatience,
		proto.Request{Op: "chat.redact", Fields: fields})
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleetc:", err)
		os.Exit(2)
	}
	if !resp.OK {
		fmt.Fprintln(os.Stderr, "fleetc:", resp.Text())
		os.Exit(2)
	}
	var data chatAnswer
	if err := json.Unmarshal(resp.Data, &data); err != nil {
		fmt.Fprintln(os.Stderr, "fleetc: chat.redact answer:", err)
		os.Exit(2)
	}
	chatPrint(data)
	os.Exit(data.RC)
}

// callBefore bounds a pending carry's dial, hello, and RPC by one cutoff. `holds` is a chat.wait, whose hold_ms is cut to fit.
func callBefore(sockPath, keyFile string, timeout time.Duration, until time.Time, holds bool, req proto.Request) (proto.Response, error) {
	sockPath, key, err := callTarget(sockPath, keyFile)
	if err != nil {
		return proto.Response{}, err
	}
	// chat.wait uses only the primary socket. DialKey gives the same allowance to
	// dial and hello separately, so cap each at half of what's left for both.
	phase := min(timeout, time.Until(until)/2)
	if phase <= 0 {
		return proto.Response{}, os.ErrDeadlineExceeded
	}
	c, err := sock.DialKey(sockPath, phase, key)
	if err != nil {
		return proto.Response{}, err
	}
	defer c.Close()
	left := time.Until(until)
	if left <= 0 {
		return proto.Response{}, os.ErrDeadlineExceeded
	}
	if left < timeout {
		timeout = left
		if !holds {
			return c.Call(req, timeout)
		}
		// Let the front finish its hold before the client's read deadline.
		hold := int((left - min(left/2, 100*time.Millisecond)) / time.Millisecond)
		if requested, ok := req.Fields["hold_ms"].(int); ok {
			hold = min(hold, requested)
		}
		req.Fields = maps.Clone(req.Fields)
		req.Fields["hold_ms"] = hold
	}
	return c.Call(req, timeout)
}

// runChatWait is `fleet chat wait`, the one-shot beacon: it holds on fleetd until a ring, prints the line, tells fleetd it printed, and
// exits, and the exit is the wake. A connection that fails is not an answer: it comes back when fleetd does, and the wake cursor and doorbell
// state fleetd keeps on disk stand where they stood, so a restart loses no row and rings nothing twice.
// chatJoinCallMs bounds a wait's own join, one call: the typed join's locks and baselines inside one deadline.
const chatJoinCallMs = 30000

// chatWaitNoRoster is what a wait answered no_roster does. `own` says the wait is the key's own seat's. The join is the
// key's own row with the key's canonical session (fleetd reads the identity from the key, never the environment), so a
// subagent of a seat at most writes the row its parent would have written. It joins when the wait is its own, the process
// carries FLEET_CHAT_NAME (the mark of a seat a harness started; a person's bare shell has none) and this process has not
// joined yet; the join's own lines are said on stderr. -> whether the wait arms again. The caller prints fleetd's refusal
// when it does not, as it always did.
func chatWaitNoRoster(own bool, room string, joined bool, join func(op string, fields map[string]any) chatAnswer, said io.Writer) bool {
	if joined || !own || os.Getenv("FLEET_CHAT_NAME") == "" {
		return false
	}
	data := join("chat.join", chatJoinFields("", room, "derived"))
	fmt.Fprintln(said, "fleetc: this seat had no chat roster row; joined it as `fleet chat join` does, and arms again")
	for _, line := range data.Lines {
		fmt.Fprintln(said, line)
	}
	return true
}

func runChatWait(args []string) {
	fs := flag.NewFlagSet("chat wait", flag.ExitOnError)
	sockPath := fs.String("sock", "", "fleetd socket path (default: resolve)")
	keyFile := fs.String("key-file", "", "the caller's own <seat>.json (default: $FLEETD_KEY_FILE)")
	timeoutS := fs.Float64("timeout", 0, "give up after this many seconds, with nothing rung (default: never)")
	hold := fs.Int("hold-ms", 0, "how long one call holds before asking again (default: 25000 ms)")
	room := fs.String("room", "", "the seat's primary room (default: FLEET_CHAT_ROOM, then its home room, then main)")
	seat := fs.String("seat", "", "must be the seat this key proves")
	ambient := fs.Bool("ambient", false, "wake on home-room chatter too, not only rows addressed to this seat")
	follow := fs.Bool("follow", false, "keep waiting after each ring")
	once := fs.Bool("once", false, "with --follow: end after one ring")
	bundle := fs.Int("bundle", 0, "hold plain rows and name them together in one line this many seconds after the first; the owner's rows, DMs (not an [FYI] or a [NO REPLY]), asks, answers and [P0] still come at once (default: hold none)")
	replace := fs.Bool("replace", false, "rotate the last wait: your own seat's, which the newest wait always does, or, when --seat names another seat, take that seat's waits down (needs seats.manage) and arm nothing")
	down := fs.Bool("down", false, "retire this seat's wait and arm nothing")
	caughtUp := fs.Bool("caught-up", false, "advance this seat's delivery and wake cursors to the room end and exit")
	hook := fs.Bool("hook", false, "fleet's own hook holds this wait (fleetc hook --wait): its line goes to stderr, and it ends with 75 when it rang")
	waiter := fs.String("waiter", "", "with --down: PID:START, one waiter as a census record names it; only the wait of that exact process incarnation is retired, and nothing when it is not parked")
	idle := fs.String("idle", "", "wait until SEAT's current turn ends (or return immediately if already idle); ends by itself after 12 hours")
	// The folded spellings refuse by name before Go's own "flag provided but not defined": each names the one live path
	// (chatWaitFolded), and the refusal never depends on the flags a seat happened to type around it.
	if folded := chatWaitFoldText(args); folded != "" {
		fmt.Fprintln(os.Stderr, folded)
		os.Exit(2)
	}
	chatRefuseUnknownFlag("fleet chat wait", transportFlags().with(chatFlags{
		"timeout": true, "hold-ms": true, "bundle": true, "room": true, "seat": true, "waiter": true, "idle": true,
		"ambient": false, "follow": false, "once": false, "replace": false, "down": false, "caught-up": false, "hook": false,
	}), args)
	fs.Parse(args)
	wake := os.Stdout
	var inbox *hookInbox
	if *hook {
		wake, inbox = hookWaitQuiet(), hookInboxOf()
	}
	noPositional(fs, "usage: fleet chat wait [--seat S] [--room R] [--ambient] [--timeout SECONDS] [--follow [--once]] [--bundle SECONDS] [--replace] [--down [--waiter PID:START]] [--idle SEAT]")
	if refusal := chatWaitRefusal(setFlags(fs), *seat, *waiter); refusal != "" {
		fmt.Fprintln(os.Stderr, refusal)
		os.Exit(2)
	}
	if setFlags(fs)["idle"] && strings.TrimSpace(*idle) == "" {
		fmt.Fprintln(os.Stderr, "fleet chat wait: --idle requires a seat name")
		os.Exit(2)
	}
	if why := chatWaitUnreachable(*sockPath, *keyFile); why != "" {
		fmt.Fprintln(os.Stderr, why)
		os.Exit(2)
	}
	if *idle != "" {
		runChatWaitIdle(*sockPath, *keyFile, strings.TrimSpace(*idle), *timeoutS, *hold)
		return
	}
	if *caughtUp {
		up := map[string]any{}
		if *room != "" {
			up["room"] = *room
		}
		if session := chatSession(); session != "" {
			up["session"] = session
		}
		chatPrint(chatCall(*sockPath, *keyFile, chatJoinCallMs, "chat.caught_up", up, false))
		return
	}
	var deadline time.Time
	if *timeoutS > 0 {
		deadline = time.Now().Add(time.Duration(*timeoutS * float64(time.Second)))
	}
	if *hook {
		deadline = hookWaitEnd()
	} else if *down || *replace {
		other, err := chatOtherSeat(*sockPath, *keyFile, *seat, deadline)
		if err != nil {
			fmt.Fprintln(os.Stderr, "fleetc: whose key this is:", err)
			os.Exit(2)
		}
		// Another seat's waits come down by its name and nothing is armed: a key never waits as another seat.
		if *down || other != "" {
			chatWaitDown(*sockPath, *keyFile, other, *waiter)
			return
		}
	}
	// A wait that arms, whose ring could reach no one, refuses before it takes one: its rows stay unread for a wait that is read (fleet/446).
	noReader := func(why string) {
		resp, err := callOp(*sockPath, *keyFile, 10*time.Second, chatNoReaderRequest(why, *follow, chatSession()))
		fmt.Fprintln(os.Stderr, chatNoReaderText(*seat, why, resp, err))
		os.Exit(2)
	}
	if why := chatWaitNoReader(); why != "" {
		noReader(why)
	}
	client := chatClientFacts()
	// The release this wait runs: a seat moved onto another is answered `moved`, and the wait carries over in place (waitcarry.go).
	if release := chatWaitRelease(); release != "" {
		client["release"] = release
	}
	// `--replace` on this key's own seat: the caller asked to supersede its last wait, which the newest wait does anyway, but
	// which the duplicate-beacon check would otherwise refuse as a second live arm. Forwarded here (a client fact, so a fleetd
	// that does not know it ignores it) so that path runs instead of a refusal (task/330).
	if *replace {
		client["replace"] = true
	}
	if *bundle > 0 {
		client["bundle"] = *bundle
	}
	if *hook {
		client["hook"], client["inbox"], client["carries"] = true, inbox != nil, true
	}
	fields := map[string]any{"client": client}
	if *hold > 0 {
		fields["hold_ms"] = *hold
	}
	if session := chatSession(); session != "" {
		fields["session"] = session
	}
	if *ambient {
		fields["ambient"] = true
	}
	if *follow {
		// A follower takes over only another follower: a one-shot of the same seat, a delegate's --room wait say, stands beside it.
		fields["follow"] = true
	}
	if *room != "" {
		fields["room"] = *room
	} else if v := os.Getenv("FLEET_CHAT_ROOM"); v != "" {
		fields["room"] = v
	}
	callTimeout := chatWaitCall
	if *hold > 0 {
		callTimeout = time.Duration(*hold)*time.Millisecond + 10*time.Second
	}
	backoff := 100 * time.Millisecond
	var transientSince time.Time
	joined := false
	carryRelease, _ := client["release"].(string)
	var carryUntil, carryAgain time.Time
	var carryTarget, carryWhy string
	carrySaid := map[string]bool{}
	printedPath := chatPrintedRingPath(*keyFile)
	printed := chatPrintedRing(printedPath)
	for {
		now := time.Now()
		until := deadline
		if !carryUntil.IsZero() && (until.IsZero() || carryUntil.Before(until)) {
			until = carryUntil
		}
		if !until.IsZero() && !now.Before(until) {
			break
		}
		if *hook && chatWaitNoReader() != "" {
			return // the session is gone
		}
		if carryRelease != "" && !carryAgain.IsZero() && !now.Before(carryAgain) {
			client["release"] = carryRelease
			carryAgain = time.Time{}
		}
		req := proto.Request{Op: "chat.wait", Fields: fields}
		var resp proto.Response
		var err error
		attemptUntil := until
		if !carryUntil.IsZero() {
			// The anonymous wait must give the next named recheck its turn.
			if !carryAgain.IsZero() && carryAgain.Before(attemptUntil) {
				attemptUntil = carryAgain
			}
			resp, err = callBefore(*sockPath, *keyFile, callTimeout, attemptUntil, true, req)
		} else {
			if !deadline.IsZero() && deadline.Sub(now) < callTimeout {
				req.Fields = maps.Clone(fields)
				req.Fields["hold_ms"] = int(deadline.Sub(now) / time.Millisecond)
			}
			resp, err = callOp(*sockPath, *keyFile, callTimeout, req)
		}
		if err != nil || !resp.OK {
			if !carryUntil.IsZero() && time.Until(until) <= 0 {
				break
			}
			if *hook && err == nil && hookWaitRefused(resp) {
				return
			}
			if err == nil && resp.Error == "no_roster" && !joined && !*hook {
				// A seat a harness started can arm before anything wrote its chat roster row (a vendor-CLI seat runs no
				// SessionStart hook): fleetd answers no_roster. The wait sends the join `fleet chat join` sends, once, and
				// arms again; a failed join prints its refusal and ends the wait as that verb would.
				own := true
				if *seat != "" {
					other, whoErr := chatOtherSeat(*sockPath, *keyFile, *seat, deadline)
					own = whoErr == nil && other == ""
				}
				room, _ := fields["room"].(string)
				if chatWaitNoRoster(own, room, joined, func(op string, joinFields map[string]any) chatAnswer {
					return chatCall(*sockPath, *keyFile, chatJoinCallMs, op, joinFields, false)
				}, os.Stderr) {
					joined = true
					continue
				}
			}
			if err == nil && resp.Error != "" && !chatWaitRearmsResponse(resp) && !*hook {
				if !chatWaitTransientRefusal(resp) {
					fmt.Fprintln(os.Stderr, "fleetc:", resp.Text())
					os.Exit(2)
				}
				window := envMs("FLEET_CHAT_WAIT_TRANSIENT_MS", 60*time.Second)
				if transientSince.IsZero() {
					transientSince = time.Now()
				}
				if window <= 0 || time.Since(transientSince) >= window {
					fmt.Fprintln(os.Stderr, "fleetc:", resp.Text())
					os.Exit(2)
				}
			}
			sleep := backoff
			if !transientSince.IsZero() {
				if rem := envMs("FLEET_CHAT_WAIT_TRANSIENT_MS", 60*time.Second) - time.Since(transientSince); rem > 0 && sleep > rem {
					sleep = rem
				}
			}
			if !attemptUntil.IsZero() {
				sleep = min(sleep, time.Until(attemptUntil))
			}
			time.Sleep(jittered(sleep))
			most := 2 * time.Second
			if *hook && err == nil {
				most = hookWaitAgain // refused, by a rest or a roster not yet written: the agent's wait outlasts it
			}
			if backoff *= 2; backoff > most {
				backoff = most
			}
			continue
		}
		backoff = 100 * time.Millisecond
		transientSince = time.Time{}
		var data struct {
			Ring       *string `json:"ring"`
			Line       string  `json:"line"`
			Digest     string  `json:"digest"`
			Token      string  `json:"token"`
			Superseded bool    `json:"superseded"`
			Moved      string  `json:"moved"`
		}
		if err := json.Unmarshal(resp.Data, &data); err != nil {
			fmt.Fprintln(os.Stderr, "fleetc: chat.wait answer:", err)
			os.Exit(2)
		}
		if data.Superseded {
			fmt.Fprintln(os.Stderr, "fleet chat wait: nothing to do. A newer wait of this seat is armed and gets the rows; do not start another.")
			return
		}
		if data.Moved != "" {
			// fleetd runs another release, or the seat was moved onto one: this process becomes that release's client, and
			// never returns from here. When it can't (the pin or `front` names another), it says why once, holds on with the
			// token it has and asks again; past the window it ends NOT ARMED.
			carryTarget, carryWhy = data.Moved, chatWaitCarry(*seat, data.Moved)
			now = time.Now()
			if carryUntil.IsZero() && !*hook { // fleet's own wait stands on as it is and asks again, however long
				carryUntil = now.Add(envMs("FLEET_CHAT_WAIT_CARRY_WINDOW_MS", 30*time.Minute))
			}
			if (!carryUntil.IsZero() && !now.Before(carryUntil)) || (!deadline.IsZero() && !now.Before(deadline)) {
				break
			}
			if !carrySaid[carryWhy] {
				carrySaid[carryWhy] = true
				fmt.Fprintln(os.Stderr, "fleet chat wait: fleetd named release "+carryTarget+" for this seat and this wait could not carry over ("+carryWhy+"); it waits on as it is and asks again")
			}
			delete(client, "release")
			carryAgain = now.Add(envMs("FLEET_CHAT_WAIT_CARRY_RETRY_MS", 15*time.Second))
			continue
		}
		fields["token"] = data.Token
		if _, named := client["release"]; named {
			// Answered with the release named and no `moved`: the front runs this wait's release, so no carry is owed.
			carryUntil = time.Time{}
		}
		if data.Digest != "" {
			fmt.Println(data.Digest)
			os.Stdout.Sync()
		}
		if data.Ring != nil && *data.Ring != "" {
			rung := proto.Request{Op: "chat.rung", Fields: map[string]any{"ring": *data.Ring}}
			ackUntil, bounded := time.Now().Add(chatPatience), !carryUntil.IsZero()
			if bounded && until.Before(ackUntil) {
				// A carry owed bounds the acknowledgement by the loop's one cutoff, the earlier of the carry window and
				// --timeout (fleet-democc-codex, meld-1795650172, meld-1795650609).
				ackUntil = until
			}
			if *data.Ring == printed {
				// The very ring this key already printed, offered again because its record never landed: record it and wait
				// on, without printing it twice. Nothing has printed in this wait yet, so the loop's cutoff (--timeout or the
				// carry window) bounds the record too. A record still refused prints it again below, as before.
				recordUntil, recordBounded := ackUntil, bounded
				if !until.IsZero() && until.Before(recordUntil) {
					recordUntil, recordBounded = until, true
				}
				if acked, err := chatRetryUntil(*sockPath, *keyFile, 5*time.Second, recordUntil, recordBounded, rung); err == nil && acked.OK {
					chatKeepPrintedRing(printedPath, "")
					printed = ""
					continue
				}
			}
			if *hook {
				if chatWaitNoReader() != "" {
					return // nobody would read it: unrecorded, it rings in the session's next wait
				}
				if inbox != nil {
					shown := inbox.put(data.Line) == nil && inbox.waitShown(func() bool {
						resp, err := callOp(*sockPath, *keyFile, hookInboxAsk, proto.Request{Op: "chat.rung",
							Fields: map[string]any{"ring": *data.Ring, "session": fields["session"], "sent": true}})
						var at struct {
							Runs bool `json:"turn_runs"`
						}
						return err == nil && resp.OK && json.Unmarshal(resp.Data, &at) == nil && at.Runs
					})
					if chatWaitNoReader() != "" {
						return
					}
					if !shown {
						inbox = nil
					}
					ackUntil = time.Now().Add(chatPatience)
				}
			}
			if inbox == nil {
				// The reader check covers stdout, not the hook's stderr. Either can fail after the offer.
				if _, err := fmt.Fprintln(wake, data.Line); err != nil {
					noReader(err.Error())
				}
				// Only files can report a delayed write failure here; pipes do not support Sync.
				if st, err := wake.Stat(); err == nil && st.Mode().IsRegular() {
					if err := wake.Sync(); err != nil {
						noReader(err.Error())
					}
				}
			}
			// Told only after it printed: a wait killed between the two rings again, which is a repeat and never a loss.
			acked, err := chatRetryUntil(*sockPath, *keyFile, 5*time.Second, ackUntil, bounded, rung)
			if err != nil || !acked.OK {
				printed = *data.Ring
				chatKeepPrintedRing(printedPath, printed)
				fmt.Fprintln(os.Stderr, "fleet chat wait: the ring printed, and fleetd has not recorded it yet; the next wait of this seat records it when offered, so it may ring again only if that record is refused too")
			} else if printed != "" {
				chatKeepPrintedRing(printedPath, "")
				printed = ""
			}
			if *follow && !*once || inbox != nil {
				continue
			}
			if *hook {
				os.Exit(hookWaitRang)
			}
			return
		}
	}
	if *hook {
		// Its time is over, or it could not go over to another release: a wait that ended in silence would leave the agent deaf.
		fmt.Fprintf(wake, "[fleet chat → %s] No message. Fleet's wait for you ended and starts again with this turn; there is nothing to do.\n", *seat)
		os.Exit(hookWaitRang)
	}
	if !carryUntil.IsZero() {
		fmt.Fprintln(os.Stderr, "fleet chat wait: NOT ARMED, re-arm: fleetd named release "+carryTarget+
			" for this seat and the carry is still refused ("+carryWhy+")")
		os.Exit(2)
	}
	os.Exit(1)
}

func runChatWaitIdle(sockPath, keyFile, target string, timeoutS float64, hold int) {
	const defaultIdleMax = 12 * time.Hour
	limit := defaultIdleMax
	if timeoutS > 0 {
		if want := time.Duration(timeoutS * float64(time.Second)); want < limit {
			limit = want
		}
	}
	deadline := time.Now().Add(limit)
	fields := map[string]any{"idle": target}
	if hold > 0 {
		fields["hold_ms"] = hold
	}
	callTimeout := chatWaitCall
	if hold > 0 {
		callTimeout = time.Duration(hold)*time.Millisecond + 10*time.Second
	}
	backoff := 100 * time.Millisecond
	for time.Now().Before(deadline) {
		req := proto.Request{Op: "chat.wait", Fields: maps.Clone(fields)}
		if rem := time.Until(deadline); rem < callTimeout {
			req.Fields["hold_ms"] = int(max(rem, 0) / time.Millisecond)
		}
		resp, err := callOp(sockPath, keyFile, callTimeout, req)
		if err != nil || !resp.OK {
			if err == nil && resp.Error != "" && !chatWaitRearmsResponse(resp) && !chatWaitTransientRefusal(resp) {
				fmt.Fprintln(os.Stderr, "fleetc:", resp.Text())
				os.Exit(2)
			}
			sleep := min(backoff, time.Until(deadline))
			if sleep > 0 {
				time.Sleep(jittered(sleep))
			}
			if backoff *= 2; backoff > 2*time.Second {
				backoff = 2 * time.Second
			}
			continue
		}
		backoff = 100 * time.Millisecond
		var data struct {
			Idle bool   `json:"idle"`
			Line string `json:"line"`
		}
		if err := json.Unmarshal(resp.Data, &data); err != nil {
			fmt.Fprintln(os.Stderr, "fleetc: chat.wait --idle answer:", err)
			os.Exit(2)
		}
		if data.Idle {
			if data.Line != "" {
				fmt.Println(data.Line)
			}
			return
		}
	}
	os.Exit(1)
}

// runIdentityAdd binds a key to a new seat or person (identity.add). The caller
// must hold that capability, and can give only what it holds.
func runIdentityAdd(args []string) {
	fs := flag.NewFlagSet("identity-add", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	kind := fs.String("kind", "seat", "seat or human")
	name := fs.String("name", "", "the label")
	public := fs.String("public-key", "", "the seat's public_key_hex")
	caps := fs.String("capabilities", "", "comma list (default: the setting seats.default_grants); reads.only among them marks a key that only reads")
	role := fs.String("role", "", "immutable intended seat role; custom capability enrollment without one stays untyped")
	fs.Parse(args)
	noPositional(fs, "usage: fleetc identity-add --name N --public-key HEX [--kind seat|human] [--role ROLE] [--capabilities A,B] [--sock PATH] [--timeout MS] [--key-file PATH]")
	fields := map[string]any{"kind": *kind, "name": *name, "public_key": *public}
	if *role != "" {
		fields["role"] = *role
	}
	if *caps != "" {
		fields["capabilities"] = strings.Split(*caps, ",")
	}
	callAndPrint(*sockPath, *keyFile, *timeoutMs, proto.Request{Op: "identity.add", Fields: fields})
}

// runIdentityGrant opts an existing identity into explicitly named capabilities.
// fleetd owns target matching and authorization; no role defaults are added here.
func runIdentityGrant(args []string) {
	fs := flag.NewFlagSet("identity-grant", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	name := fs.String("name", "", "the enrolled seat's label")
	public := fs.String("public-key", "", "the enrolled seat's public_key_hex")
	caps := fs.String("capabilities", "", "explicit comma-separated opt-in capabilities (no default)")
	project := fs.String("project", "", "authored target project, required only for settings.scoped_set")
	key := fs.String("key", "", "this grant's request id, reused on retry")
	principal := fs.String("principal", "", "the target's principal_id, required only for autoswitch.run")
	revoke := fs.Bool("revoke", false, "take back autoswitch.run (alone): terminal for that key, its other grants kept")
	fs.Parse(args)
	const usage = "usage: fleet identity grant --name N --public-key HEX --capabilities A,B --key REQUEST [--project P (settings.scoped_set only)] [--principal ID [--revoke] (autoswitch.run only)] [--sock PATH] [--timeout MS] [--key-file PATH]"
	noPositional(fs, usage)
	if *name == "" || *public == "" || *caps == "" || *key == "" {
		fmt.Fprintln(os.Stderr, usage)
		os.Exit(2)
	}
	if (*caps == "settings.scoped_set") != (*project != "") || strings.ContainsAny(*project, "/\\\\") || *project == "." || *project == ".." {
		fmt.Fprintln(os.Stderr, "fleet identity grant: settings.scoped_set alone requires a plain --project; secret opt-ins take no --project\n"+usage)
		os.Exit(2)
	}
	if (*caps == "autoswitch.run") != (*principal != "") || (*revoke && *caps != "autoswitch.run") {
		fmt.Fprintln(os.Stderr, "fleet identity grant: autoswitch.run alone requires --principal, and --revoke goes only with it\n"+usage)
		os.Exit(2)
	}
	fields := map[string]any{
		"name": *name, "public_key": *public, "capabilities": strings.Split(*caps, ","), "key": *key,
	}
	if *project != "" {
		fields["project"] = *project
	}
	if *principal != "" {
		fields["principal"] = *principal
	}
	if *revoke {
		fields["revoke"] = true
	}
	callAndPrint(*sockPath, *keyFile, *timeoutMs, proto.Request{Op: "identity.grant", Fields: fields})
}

// runIdentityReconcile repairs only omissions from a declared seat role; arbitrary grant lists are not an input.
func runIdentityReconcile(args []string) {
	fs := flag.NewFlagSet("identity-reconcile", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	name := fs.String("name", "", "the enrolled seat's label")
	public := fs.String("public-key", "", "the enrolled seat's public key")
	role := fs.String("role", "", "the declared seat role")
	key := fs.String("key", "", "this reconciliation's id, reused on retry")
	fs.Parse(args)
	noPositional(fs, "usage: fleet identity reconcile --name N --public-key HEX --role ROLE --key REQUEST [--sock PATH] [--timeout MS] [--key-file PATH]")
	callAndPrint(*sockPath, *keyFile, *timeoutMs, proto.Request{Op: "identity.reconcile", Fields: map[string]any{
		"name": *name, "public_key": *public, "role": *role, "key": *key,
	}})
}

// runIdentityRevoke ends a key at its next call (identity.revoke). A revocation is one-way: a revoked key never comes
// back, so a bare call refuses and names its two flags. --dry-run names the identity and key the call would end and
// writes nothing (fleetd's revoke preview); --confirm is the act itself, and the real revoke is unchanged.
func runIdentityRevoke(args []string) {
	fs := flag.NewFlagSet("identity-revoke", flag.ExitOnError)
	sockPath, timeoutMs, keyFile := domainFlags(fs)
	name := fs.String("name", "", "the label")
	dryRun := fs.Bool("dry-run", false, "name the identity and key this call would revoke, and write nothing")
	confirm := fs.Bool("confirm", false, "revoke for real; a revocation is one-way and a revoked key never comes back")
	fs.Parse(args)
	noPositional(fs, "usage: fleetc identity-revoke --name N (--confirm | --dry-run) [--sock PATH] [--timeout MS] [--key-file PATH]")
	if *dryRun && *confirm {
		fmt.Fprintln(os.Stderr, "fleetc identity-revoke: --dry-run and --confirm are exclusive; pass one\n"+
			"usage: fleetc identity-revoke --name N (--confirm | --dry-run) [--sock PATH] [--timeout MS] [--key-file PATH]")
		os.Exit(2)
	}
	if !*dryRun && !*confirm {
		fmt.Fprintln(os.Stderr, "fleetc identity-revoke: refusing a bare revoke; a revoked key never comes back, so name the act\n"+
			"  --dry-run  name the identity and key it would revoke, and write nothing\n"+
			"  --confirm  revoke for real")
		os.Exit(2)
	}
	fields := map[string]any{"name": *name}
	if *dryRun {
		fields["dry_run"] = true
	}
	callAndPrint(*sockPath, *keyFile, *timeoutMs, proto.Request{Op: "identity.revoke", Fields: fields})
}
