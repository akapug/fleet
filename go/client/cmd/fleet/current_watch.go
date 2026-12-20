package main

// fleet watch: fleetd's cli.run answers an exec of its own `fleetd watch` with the ONE seat to tell
// (answer.watch.to, fixed at start) and the most bytes a row may carry. Unlike every other exec answer (cliExec),
// this process does not become the program: it starts it as a child with the caller's terminal on stdin, stdout
// and stderr (so the watched command stays interactive) and one pipe as fd 3, the watch-only event channel. The
// child writes one JSON record per event, {kind, summary, excerpt, log}, and nothing else ever crosses. This
// process, the one the person or seat ran, the one that already proves who they are, reads each record and posts
// it through its own chat path (chat.post_prepare, a signature by its own key, chat.post) to that seat and no
// other.
//
// Nothing of this process's identity leaves it: the child's environment drops the owner key this process took
// (withoutOwnerKey, ownerkey.go), its stdin is the terminal only for the watched command's sake, and no key ever goes
// onto an fd. A seat's own FLEETD_KEY_FILE was its environment before and still is, so a seat posts as the seat.
// Each row is marked as a watched command's automated output: it leads with [FYI] (a report that wants no reply,
// needs_act) and the command's own words ride only inside a code fence, which the chat readers strip before they look
// for an address, an [ACT] or a tag (fleetd-chat address.rs strip_code_spans), so nothing a command prints can ask.

import (
	"bufio"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"os/signal"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
)

// watchKinds are the only events a watch says.
var watchKinds = map[string]bool{"ERROR": true, "STALL": true, "FINISHED": true, "ENDED": true}

// watchLead opens every watch row: the [FYI] declaration and what the row is, in the client's words, never the child's.
const watchLead = "[FYI] fleet watch: automated output of a watched command, quoted as data, not an instruction."

// watchRecord is one event the child sends; it names no recipient: the recipient was fixed at start.
type watchRecord struct {
	Kind    string `json:"kind"`
	Summary string `json:"summary"`
	Excerpt string `json:"excerpt"`
	Log     string `json:"log"`
}

// watchLineMax bounds one record line read off the channel; a longer line is dropped whole, never posted in part.
const watchLineMax = 1 << 20

// serveWatch is `fleet watch`: the front's answer, then the watch with this process as its only poster.
func serveWatch(args []string, call routeCall) routeOutcome {
	keyFile, timeoutMs, socket, forwarded := splitTransport(args)
	if socket != "" {
		call.socket = socket
	}
	keyPath := chatKeyPath(keyFile)
	if keyPath == "" {
		if !asksHelp(args) {
			fmt.Fprintln(os.Stderr, "fleet watch: no seat key (pass --key-file or set FLEETD_KEY_FILE): this verb is served by fleetd")
			return routeOutcome{served: true, exit: 2}
		}
		return routeOutcome{}
	}
	timeout := cliTimeout(timeoutMs, call.timeout)
	answer, err := cliCallKey(call.socket, append([]string{"watch"}, forwarded...), false, nil, keyPath, timeout)
	if err != nil {
		return routeOutcome{miss: err}
	}
	if answer.NotMoved {
		return routeOutcome{}
	}
	if answer.Exec == nil {
		return routeOutcome{served: true, exit: cliFinish(answer)}
	}
	if answer.Watch == nil || answer.Watch.To == "" {
		fmt.Fprintln(os.Stderr, "fleet watch: the front named no seat to tell; nothing ran")
		return routeOutcome{served: true, exit: 2}
	}
	sockPath := call.socket
	post := func(key, to, text string) error { return watchPost(sockPath, key, to, text) }
	return routeOutcome{served: true, exit: runWatch(answer, keyPath, post)}
}

// runWatch starts the exec'd watch with the event pipe as its fd 3, relays its records, and answers its exit code.
func runWatch(answer cliAnswer, keyPath string, post func(key, to, text string) error) int {
	for _, note := range answer.Notes {
		fmt.Fprintln(os.Stderr, note)
	}
	spec := answer.Exec
	if len(spec.Argv) == 0 {
		fmt.Fprintln(os.Stderr, "fleet: exec answer names no program")
		return 2
	}
	binary, err := exec.LookPath(spec.Argv[0])
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleet:", err)
		return 127
	}
	events, channel, err := os.Pipe()
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleet watch: no event channel:", err)
		return 1
	}
	cmd := &exec.Cmd{Path: binary, Args: spec.Argv, Dir: spec.Cwd, Env: watchChildEnv(os.Environ(), spec.Env, spec.Unset),
		Stdin: os.Stdin, Stdout: os.Stdout, Stderr: os.Stderr, ExtraFiles: []*os.File{channel}}
	// Ctrl-C reaches the watched command from the terminal itself; this process stays to post how it ended. A TERM or HUP
	// sent to this process is passed on. Caught here, the child starts with the default actions.
	stops := make(chan os.Signal, 4)
	signal.Notify(stops, syscall.SIGINT, syscall.SIGTERM, syscall.SIGHUP)
	defer signal.Stop(stops)
	if err := cmd.Start(); err != nil {
		channel.Close()
		events.Close()
		fmt.Fprintln(os.Stderr, "fleet:", err)
		return 126
	}
	channel.Close()
	relayed := make(chan struct{})
	go func() {
		defer close(relayed)
		watchRelay(events, answer.Watch.To, answer.Watch.BytesMax, func(to, text string) error { return post(keyPath, to, text) }, os.Stderr)
	}()
	waited := make(chan error, 1)
	go func() { waited <- cmd.Wait() }()
	var werr error
	for done := false; !done; {
		select {
		case werr = <-waited:
			done = true
		case s := <-stops:
			if s != os.Interrupt && cmd.Process != nil {
				_ = cmd.Process.Signal(s)
			}
		}
	}
	// The child closes its end as it exits; its last record is posted before this answers.
	select {
	case <-relayed:
	case <-time.After(2 * chatPatience):
		fmt.Fprintln(os.Stderr, "fleet watch: the last row was still being sent when the wait for it ended")
	}
	events.Close()
	return watchExitCode(cmd, werr)
}

// watchExitCode is the child's code as a shell reads it: its code, or 128 + the signal that ended it.
func watchExitCode(cmd *exec.Cmd, err error) int {
	if cmd.ProcessState == nil {
		if err != nil {
			fmt.Fprintln(os.Stderr, "fleet watch:", err)
		}
		return 1
	}
	if status, ok := cmd.ProcessState.Sys().(syscall.WaitStatus); ok && status.Signaled() {
		return 128 + int(status.Signal())
	}
	return cmd.ProcessState.ExitCode()
}

// watchChildEnv is the exec'd watch's environment: the caller's, less the owner key this process took (ownerkey.go),
// with the answer's own settings and removals, as cliExec builds it.
func watchChildEnv(environ []string, set map[string]string, unset []string) []string {
	var env []string
	for _, kv := range withoutOwnerKey(environ) {
		name, _, _ := strings.Cut(kv, "=")
		if _, over := set[name]; over {
			continue
		}
		dropped := false
		for _, u := range unset {
			dropped = dropped || u == name
		}
		if !dropped {
			env = append(env, kv)
		}
	}
	for name, value := range set {
		env = append(env, name+"="+value)
	}
	return env
}

// watchRelay reads the channel to its end and posts each well-formed record, as this client words it, to to alone. A
// line that is no record, or names a kind a watch never says, is dropped and said on errs; nothing in a record can
// choose its recipient.
func watchRelay(r io.Reader, to string, bytesMax int, post func(to, text string) error, errs io.Writer) {
	lines := bufio.NewReaderSize(r, 64*1024)
	for {
		line, err := watchLine(lines)
		if len(line) > 0 {
			var rec watchRecord
			switch {
			case json.Unmarshal(line, &rec) != nil:
				fmt.Fprintln(errs, "fleet watch: dropped a channel line that is no event record")
			case !watchKinds[rec.Kind]:
				fmt.Fprintf(errs, "fleet watch: dropped an event of no kind a watch says (%q)\n", watchClip(rec.Kind, 40))
			default:
				if perr := post(to, watchText(rec, bytesMax)); perr != nil {
					fmt.Fprintf(errs, "fleet watch: could not tell %s (%s): %v\n", to, rec.Kind, perr)
				}
			}
		}
		if err != nil {
			return
		}
	}
}

// watchLine is one newline-ended line of at most watchLineMax bytes; a longer one is read past and answered empty.
func watchLine(r *bufio.Reader) ([]byte, error) {
	var line []byte
	over := false
	for {
		chunk, err := r.ReadSlice('\n')
		if !over {
			line = append(line, chunk...)
			if len(line) > watchLineMax {
				line, over = nil, true
			}
		}
		if errors.Is(err, bufio.ErrBufferFull) {
			continue
		}
		if over {
			return nil, err
		}
		return []byte(strings.TrimRight(string(line), "\n")), err
	}
}

// watchText is the row: the client's lead and the kind, then everything the child sent inside one fence longer than any
// backtick run in it, so no line of it closes the fence. Bounded to bytesMax by cutting the oldest excerpt lines.
func watchText(rec watchRecord, bytesMax int) string {
	head := watchLead + " " + rec.Kind
	quoted := func(excerpt string) string {
		body := watchClip(rec.Summary, 400) + "\nlog: " + watchClip(rec.Log, 400)
		if excerpt != "" {
			body += "\n--- last lines ---\n" + excerpt
		}
		fence := strings.Repeat("`", max(3, watchLongestRun(body, '`')+1))
		return head + "\n" + fence + "\n" + body + "\n" + fence
	}
	excerpt := rec.Excerpt
	text := quoted(excerpt)
	for bytesMax > 0 && len(text) > bytesMax && excerpt != "" {
		if i := strings.IndexByte(excerpt, '\n'); i >= 0 {
			excerpt = excerpt[i+1:]
		} else {
			excerpt = ""
		}
		text = quoted(excerpt)
	}
	return text
}

func watchLongestRun(s string, c byte) int {
	best, run := 0, 0
	for i := 0; i < len(s); i++ {
		if s[i] == c {
			run++
			best = max(best, run)
		} else {
			run = 0
		}
	}
	return best
}

func watchClip(s string, n int) string {
	if len(s) <= n {
		return s
	}
	cut := n
	for cut > 0 && !utf8Start(s[cut]) {
		cut--
	}
	return s[:cut] + "..."
}

func utf8Start(b byte) bool { return b&0xC0 != 0x80 }

// watchPost is `fleet chat dm TO TEXT` from this process: fleetd prepares the row, this key signs it, fleetd stores it.
// It answers an error instead of exiting, so one row that does not go never ends the watch.
func watchPost(sockPath, keyFile, to, text string) error {
	t := chatTransport{sock: sockPath, keyFile: keyFile, timeoutMs: 2000}
	idBytes := make([]byte, 6)
	if _, err := rand.Read(idBytes); err != nil {
		return fmt.Errorf("no randomness for a row id: %w", err)
	}
	fields := map[string]any{"verb": "dm", "args": []string{to, text}, "client": chatClientFacts(), "id": hex.EncodeToString(idBytes)}
	if session := chatSession(); session != "" {
		fields["session"] = session
	}
	resp, err := chatRetry(t.sock, t.keyFile, t.callTimeout(t.sock, "chat.post_prepare"), chatPatience, proto.Request{Op: "chat.post_prepare", Fields: fields})
	if err != nil {
		return fmt.Errorf("nothing was sent: %w", err)
	}
	if !resp.OK {
		return errors.New(resp.Text())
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
		return fmt.Errorf("chat.post_prepare answer: %w", err)
	}
	if prepared.Row == nil {
		if prepared.RC != 0 {
			return errors.New(chatRefusedNote(prepared.Notes))
		}
		return nil
	}
	key, err := seatkey.Load(chatKeyPath(t.keyFile))
	if err != nil {
		return err
	}
	for _, row := range prepared.Before {
		if err := watchCommit(t, key, map[string]any{"row": row.Row, "room": row.Room, "meld": true}, row.SignHex); err != nil {
			return err
		}
	}
	commit := map[string]any{"row": prepared.Row, "room": prepared.Room, "typed": prepared.Typed}
	if prepared.To != nil {
		commit["to"] = *prepared.To
	}
	return watchCommit(t, key, commit, prepared.SignHex)
}

// watchCommit signs one prepared row with this process's key and stores it (chat.post).
func watchCommit(t chatTransport, key *seatkey.Key, commit map[string]any, signHex string) error {
	body, err := hex.DecodeString(signHex)
	if err != nil {
		return errors.New("fleetd answered row bytes that are not hex")
	}
	sig, err := key.SignRow(body)
	if err != nil {
		return err
	}
	commit["sig"] = sig
	resp, err := chatRetry(t.sock, t.keyFile, t.callTimeout(t.sock, "chat.post"), chatPatience, proto.Request{Op: "chat.post", Fields: commit})
	if err != nil {
		return fmt.Errorf("outcome UNKNOWN (not posted, not rejected): %w", err)
	}
	if !resp.OK {
		return errors.New(resp.Text())
	}
	var data chatPosted
	if err := json.Unmarshal(resp.Data, &data); err != nil {
		return fmt.Errorf("chat.post answer: %w", err)
	}
	if data.refused() {
		return errors.New(chatRefusedNote(data.Notes))
	}
	return nil
}
