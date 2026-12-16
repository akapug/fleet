package main

// The seat and session verbs: fleetd answers each with lines, so no wording lives here.
//
// A flag fleetd hasn't taken answers not_moved, and the front answers that spelling
// not in fleet 0.1 yet. `fleet launch` answers what to exec in this same pane.

import (
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
)

// cliCallTimeout is one call's bound: a list over every seat asks the pane host once.
const cliCallTimeout = 60 * time.Second

type cliAnswer struct {
	Lines    []string `json:"lines"`
	Notes    []string `json:"notes"`
	RC       int      `json:"rc"`
	NotMoved bool     `json:"not_moved"`
	Exec     *struct {
		Argv  []string          `json:"argv"`
		Env   map[string]string `json:"env"`
		Cwd   string            `json:"cwd"`
		Unset []string          `json:"unset"`
	} `json:"exec"`
}

// Consumed stdin cannot be replayed by a fallback; distinguish unsent from uncertain outcomes.
var errStdinNotSent = errors.New("stdin was read but the call was not sent; retry with the input again")

var errStdinSpent = errors.New("the answer was lost after stdin was read; nothing can say whether it landed")

var errStdinTimeout = errors.New("stdin: timed out")

// readStdinBounded reads r to EOF within timeout. An open pipe or socket stdin that never sends EOF
// (e.g. `fleet notify push` run under a non-TTY harness without piping a body) used to block io.ReadAll
// forever with no output and no error; bounding it by the call timeout turns that hang into a clear failure.
func readStdinBounded(r io.Reader, timeout time.Duration) ([]byte, error) {
	if timeout <= 0 {
		timeout = cliCallTimeout
	}
	if deadliner, ok := r.(interface{ SetReadDeadline(time.Time) error }); ok {
		_ = deadliner.SetReadDeadline(time.Now().Add(timeout))
	}
	type result struct {
		body []byte
		err  error
	}
	done := make(chan result, 1)
	go func() {
		body, err := io.ReadAll(r)
		done <- result{body: body, err: err}
	}()
	timer := time.NewTimer(timeout)
	defer timer.Stop()
	select {
	case res := <-done:
		if res.err != nil {
			if errors.Is(res.err, os.ErrDeadlineExceeded) {
				return nil, fmt.Errorf("%w after %s waiting for EOF (pipe a body or close stdin; nothing sent)", errStdinTimeout, timeout)
			}
			return nil, fmt.Errorf("stdin: %w", res.err)
		}
		return res.body, nil
	case <-timer.C:
		return nil, fmt.Errorf("%w after %s waiting for EOF (pipe a body or close stdin; nothing sent)", errStdinTimeout, timeout)
	}
}

// cliCall buffers stdin before dialing so slow input cannot exhaust the server request deadline.
func cliCall(socket string, words []string, readsStdin bool) (cliAnswer, error) {
	return cliCallText(socket, words, readsStdin, nil)
}

// cliCallText is cliCall with the stdin text already read, when text is not nil (`fleet inject` reads it only when it holds a
// body, before the call).
func cliCallText(socket string, words []string, readsStdin bool, text *string) (cliAnswer, error) {
	return cliCallKey(socket, words, readsStdin, text, chatKeyPath(""), cliCallTimeout)
}

// cliCallKey is cliCallText with the caller's key path and this dial's timeout already resolved. The key is the caller's
// own: --key-file wins, else $FLEETD_KEY_FILE, the same order every other authenticated verb resolves it in (callOp). A
// cli.run verb used to read only the environment AND to forward --key-file to fleetd as a verb word, so an operator's own
// --key-file was refused there as an unknown flag while the environment alone never had to be enough.
func cliCallKey(socket string, words []string, readsStdin bool, text *string, keyPath string, timeout time.Duration) (cliAnswer, error) {
	words = scheduledServiceWords(words)
	var answer cliAnswer
	if keyPath == "" {
		return answer, errors.New("no seat key (pass --key-file or set FLEETD_KEY_FILE)")
	}
	key, err := seatkey.Load(keyPath)
	if err != nil {
		return answer, err
	}
	if readsStdin && text == nil {
		if _, statErr := os.Stat(socket); os.IsNotExist(statErr) {
			return answer, statErr
		}
	}
	cwd, err := os.Getwd()
	if err != nil {
		cwd = ""
	}
	fields := map[string]any{"words": words, "cwd": cwd, "session": chatSession()}
	// One attempt id per cli.run invocation, carried unchanged across retries so fleetd's write
	// envelope deduplicates retried writes (client/PROTOCOL.md "Attempts").
	if raw := make([]byte, 16); func() bool { _, rerr := rand.Read(raw); return rerr == nil }() {
		fields["attempt"] = hex.EncodeToString(raw)
	}
	stdinConsumed := false
	if text != nil {
		fields["stdin"] = *text
		readsStdin = true
	} else if readsStdin {
		body, err := readStdinBounded(os.Stdin, timeout)
		if err != nil {
			return answer, err
		}
		fields["stdin"] = string(body)
		stdinConsumed = true
	}
	deadline := time.Now().Add(timeout)
	retryWindow := timeout / 2
	if retryWindow > 1500*time.Millisecond {
		retryWindow = 1500 * time.Millisecond
	}
	retryUntil := time.Now().Add(retryWindow)
	backoff := 25 * time.Millisecond
	for {
		left := time.Until(deadline)
		if left <= 0 {
			left = time.Millisecond
		}
		c, err := sock.DialKey(socket, left, key)
		if err != nil {
			if stdinConsumed {
				return answer, fmt.Errorf("%w (%v)", errStdinNotSent, err)
			}
			return answer, err
		}
		resp, err := c.Call(proto.Request{Op: "cli.run", Fields: fields}, left)
		c.Close()
		if err != nil {
			if readsStdin {
				return answer, fmt.Errorf("%w (%v)", errStdinSpent, err)
			}
			return answer, err
		}
		if !resp.OK {
			if resp.Error == "unsupported_field" && fields["attempt"] != nil {
				delete(fields, "attempt")
				continue
			}
			if resp.Error == "work_saturated" && time.Now().Before(retryUntil) {
				sleep := backoff
				if rem := time.Until(retryUntil); sleep > rem {
					sleep = rem
				}
				time.Sleep(sleep)
				if backoff *= 2; backoff > 200*time.Millisecond {
					backoff = 200 * time.Millisecond
				}
				continue
			}
			return answer, errors.New(resp.Text())
		}
		if err := json.Unmarshal(resp.Data, &answer); err != nil {
			return answer, fmt.Errorf("cli.run answer: %w", err)
		}
		return answer, nil
	}
}

// readsStdin names the verbs that take a body on stdin. `configs edit` reads a pipe or a file, never a terminal:
// gen 1 refused an interactive write, so a terminal sends no body and the verb refuses it as empty.
func readsStdin(words []string) bool {
	if len(words) > 1 && words[0] == "configs" && words[1] == "edit" {
		info, err := os.Stdin.Stat()
		return err == nil && info.Mode()&os.ModeCharDevice == 0
	}
	if len(words) > 1 && words[0] == "handoff" && words[1] == "check" {
		for _, word := range words[2:] {
			if word == "--hook-json" {
				return true
			}
		}
	}
	if len(words) > 1 && words[0] == "notify" && words[1] == "push" {
		// The page's body: a pipe or a file, never a terminal, and nothing for a dry run or a help.
		if slices.Contains(words[2:], "--dry-run") || asksHelp(words[2:]) {
			return false
		}
		info, err := os.Stdin.Stat()
		return err == nil && info.Mode()&os.ModeCharDevice == 0
	}
	if len(words) > 1 && words[0] == "harness" && words[1] == "seat-home-claims" && !asksHelp(words[2:]) {
		// The sweep's {path, branch} rows, piped; a terminal gives none.
		info, err := os.Stdin.Stat()
		return err == nil && info.Mode()&os.ModeCharDevice == 0
	}
	if len(words) > 1 && words[0] == "clarity" && words[1] == "check" && !asksHelp(words[2:]) {
		// The text to judge: a pipe or a file, never a terminal (a tty means gen 1's no-input refusal, not a wait).
		info, err := os.Stdin.Stat()
		return err == nil && info.Mode()&os.ModeCharDevice == 0
	}
	if len(words) == 3 && words[0] == "secrets" && (words[1] == "put" || words[1] == "rotate") && !asksHelp(words[2:]) {
		// The value comes on stdin, never in argv: both ops that store one (fleetd/toolsecrets.py USAGE).
		return true
	}
	if len(words) > 2 && words[0] == "capacity" && words[1] == "stated" && words[2] == "paste" && !asksHelp(words[3:]) &&
		!slices.Contains(words[3:], "--text") {
		// The owner's console usage block (fleetd/usagestated.py parse_paste): a pipe or a file, never a terminal.
		info, err := os.Stdin.Stat()
		return err == nil && info.Mode()&os.ModeCharDevice == 0
	}
	if len(words) > 1 && words[0] == "secrets" && words[1] == "run" && !asksHelp(words[2:]) {
		// The bound tool's body: a pipe or a file, never a terminal, and nothing after `--` is a body (fleetd/toolsecrets.py).
		info, err := os.Stdin.Stat()
		return err == nil && info.Mode()&os.ModeCharDevice == 0
	}
	return len(words) > 1 && words[0] == "handoff" && words[1] == "write"
}

func cliFinish(answer cliAnswer) int {
	return cliFinishEnd(answer, "\n")
}

// cliFinishEnd is cliFinish with `end` after each stdout line: a newline, or NUL for an answer whose lines are argv words
// (restoreLaunchEnd).
func cliFinishEnd(answer cliAnswer, end string) int {
	if answer.Exec != nil {
		cliExec(answer)
	}
	for _, line := range answer.Lines {
		fmt.Print(line, end)
	}
	for _, note := range answer.Notes {
		fmt.Fprintln(os.Stderr, note)
	}
	return answer.RC
}

// cliExec becomes the program fleetd named, in this pane, and returns only on failure.
func cliExec(answer cliAnswer) {
	spec := answer.Exec
	if len(spec.Argv) == 0 {
		fmt.Fprintln(os.Stderr, "fleet: exec answer names no program")
		os.Exit(2)
	}
	binary, err := exec.LookPath(spec.Argv[0])
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleet:", err)
		os.Exit(127)
	}
	if spec.Cwd != "" {
		if err := os.Chdir(spec.Cwd); err != nil {
			fmt.Fprintln(os.Stderr, "fleet:", err)
			os.Exit(1)
		}
	}
	env := []string{}
	for _, kv := range withoutOwnerKey(os.Environ()) { // a harness fleetd names is never the owner (ownerkey.go)
		name, _, _ := strings.Cut(kv, "=")
		_, set := spec.Env[name]
		if !set && !slices.Contains(spec.Unset, name) {
			env = append(env, kv)
		}
	}
	for name, value := range spec.Env {
		env = append(env, name+"="+value)
	}
	err = syscall.Exec(binary, spec.Argv, env)
	fmt.Fprintln(os.Stderr, "fleet:", err)
	os.Exit(126)
}

// serveCLI is a routed verb fleetd's cli.run answers. A flag not taken is not yet; a call with no key says what it needs.
func serveCLI(words ...string) func(args []string, call routeCall) routeOutcome {
	return serveCLIText(nil, words...)
}

// scheduledServiceWords carries the upstream timer's identity across its authenticated RPC. Every outbound cli.run
// shares cliCallKey, so saved direct and routed calls cannot diverge. Only that one marker is forwarded; an ordinary
// operator request stays explicit, and other services' environment is not part of this contract.
func scheduledServiceWords(words []string) []string {
	if len(words) > 0 && words[0] == "upstream-watch" && os.Getenv("FLEETD_SCHEDULED") == "fleet-upstream-watch" &&
		!slices.Contains(words[1:], "--scheduled") {
		return append(slices.Clone(words), "--scheduled")
	}
	return words
}

// serveCLIText is serveCLI handing a stdin text the front already read (nil: the verb reads its own, or none).
func serveCLIText(text *string, verb ...string) func(args []string, call routeCall) routeOutcome {
	return func(args []string, call routeCall) routeOutcome {
		// The transport flags are this client's, never the verb's: --key-file is the caller's own key (resolved
		// --key-file then $FLEETD_KEY_FILE, as every other authenticated verb does), and --sock/--timeout are this dial's.
		// They are taken from the head only, so a word after `--` (`fleet secrets run REF -- TOOL --key-file X`) reaches
		// the verb instead of being eaten here.
		keyFile, timeoutMs, socket, forwarded := splitTransport(args)
		if socket != "" {
			call.socket = socket
		}
		keyPath := chatKeyPath(keyFile)
		restoring := len(verb) == 1 && verb[0] == "seat" && len(forwarded) > 0 && forwarded[0] == "restore-launch"
		if keyPath == "" {
			if restoring && !asksHelp(forwarded) {
				return serveRestoreAsk(forwarded[1:], call)
			}
			if !asksHelp(args) {
				fmt.Fprintf(os.Stderr, "fleet %s: no seat key (pass --key-file or set FLEETD_KEY_FILE): this verb is served by fleetd\n",
					strings.Join(verb, " "))
				return routeOutcome{served: true, exit: 2}
			}
			return routeOutcome{}
		}
		timeout := cliCallTimeout
		if timeoutMs > 0 {
			timeout = time.Duration(timeoutMs) * time.Millisecond
		}
		all := append(append([]string{}, verb...), forwarded...)
		answer, err := cliCallKey(call.socket, all, readsStdin(all), text, keyPath, timeout)
		if errors.Is(err, errStdinSpent) || errors.Is(err, errStdinNotSent) || errors.Is(err, errStdinTimeout) {
			fmt.Fprintln(os.Stderr, "fleet:", err)
			return routeOutcome{served: true, exit: 2}
		}
		if err != nil {
			return routeOutcome{miss: err}
		}
		if answer.NotMoved {
			return routeOutcome{}
		}
		if restoring && !asksHelp(forwarded) { // asked-for help is prose, newline-ended on both doors
			return routeOutcome{served: true, exit: cliFinishEnd(answer, restoreLaunchEnd(forwarded[1:]))}
		}
		return routeOutcome{served: true, exit: cliFinish(answer)}
	}
}

// restoreLaunchEnd ends each line of a `fleet seat restore-launch` answer: NUL when the words after the verb open with --nul,
// the verb's own rule (fleetd/seats/restorelaunch.py serve), else a newline. The claude entry shim asks with --nul and reads
// the launch words NUL-delimited (fleetd/seats/claude_shim.sh), so a newline-ended answer is one word naming no program:
// 11-25 a keyed shell's restore went through cli.run, printed newlines, and the shim's exec failed "No such file or
// directory". Both doors print through it: the keyless seat.restore (serveRestoreAsk) and the keyed cli.run.
func restoreLaunchEnd(words []string) string {
	if len(words) > 0 && words[0] == "--nul" {
		return "\x00"
	}
	return "\n"
}

// splitTransport takes this client's own flags out of a cli.run verb's argv, before any `--`: --key-file and --sock take a
// value (or `=value`), --timeout takes positive milliseconds. Nothing is dropped silently: a flag with no value is left as
// the verb's word, so the verb refuses it rather than the client guessing. Everything from a bare `--` on is the verb's and
// stays, so a tool argument that spells a flag is never eaten. It mirrors sock.SplitClientFlags, which cannot be reused here
// because it walks the whole argv, `--` tail included.
func splitTransport(args []string) (keyFile string, timeoutMs int, socket string, forwarded []string) {
	forwarded = make([]string, 0, len(args))
	for i := 0; i < len(args); i++ {
		word := args[i]
		if word == "--" {
			return keyFile, timeoutMs, socket, append(forwarded, args[i:]...)
		}
		name, value, joined := strings.Cut(word, "=")
		if name != "--key-file" && name != "--sock" && name != "--timeout" {
			forwarded = append(forwarded, word)
			continue
		}
		if !joined {
			if i+1 >= len(args) {
				forwarded = append(forwarded, word) // no value to take: leave it for the verb to refuse
				continue
			}
			i++
			value = args[i]
		}
		switch name {
		case "--key-file":
			keyFile = value
		case "--sock":
			socket = value
		case "--timeout":
			if n, err := strconv.Atoi(value); err == nil && n > 0 {
				timeoutMs = n
			}
		}
	}
	return keyFile, timeoutMs, socket, forwarded
}

// serveRestoreAsk is the claude entry shim's restore question (`fleet seat restore-launch -- <claude argv>`) from a shell with no
// seat key: a pane host restoring a window carries none (11-11 night, three seats came up bare). fleetd's seat.restore answers it
// with no proof, to the socket peer that is fleetd's own user, and only maps a session id to its seat's `fleet launch` words; no
// credential travels either way, and that start finds the seat's own key file by its path (serveLaunch).
func serveRestoreAsk(words []string, call routeCall) routeOutcome {
	c, err := sock.Dial(call.socket, cliCallTimeout)
	if err != nil {
		return routeOutcome{miss: err}
	}
	defer c.Close()
	resp, err := c.Call(proto.Request{Op: "seat.restore", Fields: map[string]any{"words": words}}, cliCallTimeout)
	if err != nil {
		return routeOutcome{miss: err}
	}
	if !resp.OK {
		return routeOutcome{miss: errors.New(resp.Text())}
	}
	var answer cliAnswer
	if err := json.Unmarshal(resp.Data, &answer); err != nil {
		return routeOutcome{miss: fmt.Errorf("seat.restore answer: %w", err)}
	}
	return routeOutcome{served: true, exit: cliFinishEnd(answer, restoreLaunchEnd(words))}
}

// launchSeatName is a seat name `fleet launch` may read a key file for: the register's own grammar (fleetd/seats/register.py).
var launchSeatName = regexp.MustCompile(`\A[A-Za-z0-9._-]{1,64}\z`)

// launchKeyDir is where each seat's enrolled key file lives under the fleet global dir (fleetd setting seats.key_dir's default).
const launchKeyDir = "keys"

// serveLaunch is `fleet launch --seat S`. A pane host starts a native seat with no key in its environment (Orca's pane command
// is `fleet launch --seat S -- ...`), so with FLEETD_KEY_FILE unset the seat's own key file is the caller's: fleetd starts a
// seat only for itself or a seats.manage holder, and that key names the seat.
func serveLaunch(args []string, call routeCall) routeOutcome {
	if seat := launchSeat(args); seat != "" && !planOnly(args) {
		enrolSeat(call.release, seat) // a seat's first launch with no key of its own gets one (seatenrol.go)
	}
	if os.Getenv("FLEETD_KEY_FILE") == "" {
		if seat := launchSeat(args); seat != "" {
			if global, err := envhome.GlobalDir(); err == nil {
				path := filepath.Join(global, launchKeyDir, seat+".json")
				if info, err := os.Stat(path); err == nil && info.Mode().IsRegular() {
					os.Setenv("FLEETD_KEY_FILE", path)
				}
			}
		}
	}
	return serveCLI("launch")(args, call)
}

// launchSeat is the --seat word before any `--`, or "" when there is none or it is no seat name.
func launchSeat(args []string) string {
	for i, arg := range args {
		if arg == "--" {
			break
		}
		name, value, joined := strings.Cut(arg, "=")
		if name != "--seat" {
			continue
		}
		if !joined {
			if i+1 >= len(args) {
				return ""
			}
			value = args[i+1]
		}
		if launchSeatName.MatchString(value) {
			return value
		}
		return ""
	}
	return ""
}

// A review selector is a new read, not an old seat-list spelling. A missing
// native answer must not silently turn it into an unqualified old roster.
// Explicit not_moved (a flag fleetd has not taken) answers not-yet.
func serveSeatList(args []string, call routeCall) routeOutcome {
	review, nativeShape := false, true
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "--review":
			review = true
			if i+1 < len(args) {
				i++
			}
		case "--json":
		default:
			nativeShape = false // old flags, selectors and literal -- keep their route
		}
	}
	review = review && nativeShape
	if review && chatKeyPath("") == "" {
		fmt.Fprintln(os.Stderr, "fleet seat list: review context UNKNOWN: no seat key (set FLEETD_KEY_FILE)")
		return routeOutcome{served: true, exit: 2}
	}
	answer := serveCLI("seat", "list")(args, call)
	if review && !answer.served {
		why := "the native service did not serve --review"
		if answer.miss != nil {
			why = answer.miss.Error()
		}
		fmt.Fprintln(os.Stderr, "fleet seat list: review context UNKNOWN; native answer unavailable:", why)
		return routeOutcome{served: true, exit: 2}
	}
	return answer
}

// `fleet chat seats --for X` is the review eligibility list (fleetd/seats/review_reason.py), the same answer a meld invite
// with --tip refuses on; bare `fleet chat seats [--all] [--room R]` is the roster (fleetd/seats/roster_view.py). A --for that
// reaches no native answer is UNKNOWN, never an unqualified old roster.
func serveChatSeats(args []string, call routeCall) routeOutcome {
	asked := false
	for _, arg := range args {
		if arg == "--" {
			break
		}
		if name, _, _ := strings.Cut(arg, "="); name == "--for" {
			asked = true
		}
	}
	if !asked {
		// The roster: fleetd's (fleetd/seats/roster_view.py). Its domain's writer is this tree, so a miss is refused, never gen 1's.
		return serveCLI("chat", "seats")(args, call)
	}
	if chatKeyPath("") == "" {
		fmt.Fprintln(os.Stderr, "fleet chat seats --for: review eligibility UNKNOWN: no seat key (set FLEETD_KEY_FILE)")
		return routeOutcome{served: true, exit: 2}
	}
	answer := serveCLI("chat", "seats")(args, call)
	if !answer.served {
		why := "the native service did not serve --for"
		if answer.miss != nil {
			why = answer.miss.Error()
		}
		fmt.Fprintln(os.Stderr, "fleet chat seats --for: review eligibility UNKNOWN; native answer unavailable:", why)
		return routeOutcome{served: true, exit: 2}
	}
	return answer
}

// Historical calls may have minted a rewind before losing their reply. Only an
// explicit not_moved answer may fall back; transport failure must never replay it.
func serveHistorical(word string) func(args []string, call routeCall) routeOutcome {
	return func(args []string, call routeCall) routeOutcome {
		answer, err := cliCall(call.socket, append([]string{word}, args...), false)
		if err != nil {
			fmt.Fprintln(os.Stderr, "fleet history: answer unknown; not retrying:", err)
			return routeOutcome{served: true, exit: 2}
		}
		if answer.NotMoved {
			return routeOutcome{}
		}
		return routeOutcome{served: true, exit: cliFinish(answer)}
	}
}

// runCLIVerb is `fleetc cli WORDS...`: the same call with no route table, for a proof or a shell, on FLEETD_SOCK.
func runCLIVerb(words []string) {
	answer, err := cliCall(sock.Resolve(), words, readsStdin(words))
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleetc:", err)
		os.Exit(2)
	}
	if answer.NotMoved {
		fmt.Fprintln(os.Stderr, "fleetc: not moved:", strings.Join(answer.Notes, "; "))
		os.Exit(2)
	}
	os.Exit(cliFinish(answer))
}
