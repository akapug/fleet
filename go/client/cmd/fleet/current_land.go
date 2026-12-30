package main

import (
	"bytes"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
)

var (
	landServiceSubs           = []string{"check", "revert", "withdraw", "batch", "on-main", "report", "trains"}
	landServiceElsewhere      = []string{"-h", "--help", "help"}
	landServiceElsewhereFlags = []string{"--fix", "--via-fabd", "--json", "--past-jam"}
)

func serveLandService(args []string, call routeCall) routeOutcome {
	if !landServiceServes(args) {
		return serveLand(args, call)
	}
	socket := call.socket
	if explicit := os.Getenv("FLEETD_SOCK"); explicit != "" {
		socket = explicit
	}
	// The front reads no pipe: the words of an answer go as one word.
	if i := slices.Index(args, "--stdin"); i >= 0 && args[0] == "answer" {
		body, err := readStdinBounded(os.Stdin, stdinBodyWait)
		if err != nil || len(bytes.TrimSpace(body)) == 0 {
			fmt.Fprintln(os.Stderr, "fleet land answer: --stdin carried no text")
			return routeOutcome{served: true, exit: 2}
		}
		args = append(slices.Delete(slices.Clone(args), i, i+1), string(bytes.TrimSpace(body)))
	}
	logs := landLogs()
	started := time.Now()
	words := append([]string{"land"}, args...)
	answer, err := landServiceCall(socket, words)
	if err == nil && answer.Ask != nil {
		if why := landAsk(*answer.Ask, landShellIsNoPersons(), os.Stdin, os.Stdout); why != "" {
			fmt.Fprintln(os.Stderr, "fleet land yes: "+why)
			return routeOutcome{served: true, exit: 1}
		}
		words = append(words, "--code", answer.Ask.Code)
		answer, err = landServiceCall(socket, words)
	}
	if len(args) > 0 && args[0] == "enter" && !landEnterDry(args[1:]) {
		for waited := false; err == nil && answer.RC == 3 && !answer.NotMoved && answer.Exec == nil && time.Since(started) < landEnterWait; waited = true {
			if !waited {
				fmt.Fprintln(os.Stderr, "still working, I wait up to 100 s")
			}
			answer, err = landServiceCall(socket, words)
		}
	}
	var lost *landLost
	if errors.As(err, &lost) {
		return routeOutcome{served: true, exit: lost.finish(args, logs)}
	}
	var down *sock.ServerDown
	if errors.As(err, &down) {
		fmt.Fprintf(os.Stderr, "%s: %v\n", strings.Join(append([]string{"fleet land"}, args[:min(len(args), 1)]...), " "), down)
		return routeOutcome{served: true, exit: 1}
	}
	if err != nil && len(args) > 0 && landIn(landNextWords, args[0]) {
		// The front's own words, or none was ever reached: either way no order was given.
		fmt.Fprintf(os.Stderr, "fleet land %s: not handed in: %v. Next: the same words again\n", args[0], err)
		return routeOutcome{served: true, exit: 1}
	}
	if err != nil && len(args) > 0 && args[0] == "answer" {
		fmt.Fprintf(os.Stderr, "fleet land answer: no answer arrived: %v. Next: look at the request's page before a second try\n", err)
		return routeOutcome{served: true, exit: 1}
	}
	if err != nil {
		// The call may have reached the service: what it did is in its land record, never guessed here.
		fmt.Fprintf(os.Stderr, "fleet land: the land service's answer did not arrive: %v; what this land did is UNKNOWN here: read `fleet land heads` before landing again\n", err)
		landAnnounceExit(1, call.verb)
		return routeOutcome{served: true, exit: 1}
	}
	if answer.NotMoved || answer.Exec != nil {
		fmt.Fprintln(os.Stderr, "fleet land: the land service sent an answer that is not a land's")
		landAnnounceExit(1, call.verb)
		return routeOutcome{served: true, exit: 1}
	}
	return routeOutcome{served: true, exit: cliFinish(answer)}
}

// landServiceCall is one land asked of the service: cli.run with one attempt id for the whole land. A land outlives the
// front's handler deadline (fleetd.handler_timeout_s) whenever its push runs tests, and the front answers handler_deadline
// while the land runs on; the same request with the same attempt joins that run (the front's attempts memo) instead of
// starting another, so this asks again for as long as the front says the land is still running. The client keeps no budget
// of its own: only the service knows how long a land may take (its push clocks for every push it makes, its reads, and
// its turn behind the other lands of one destination), and the service ends every land by those clocks. A try that gets no
// answer, or any other refusal, ends the wait, and what the land did is then read from its record. The words of the new
// landing system (landNextWords) go on over a change of the front: landAgain.
func landServiceCall(socket string, words []string) (cliAnswer, error) {
	var answer cliAnswer
	keyPath := chatKeyPath("")
	if keyPath == "" {
		return answer, errors.New("no seat key (pass --key-file or set FLEETD_KEY_FILE)")
	}
	key, err := seatkey.Load(keyPath)
	if err != nil {
		return answer, err
	}
	cwd, err := os.Getwd()
	if err != nil {
		return answer, fmt.Errorf("no working directory to land from: %w", err)
	}
	raw := make([]byte, 16)
	if _, err := rand.Read(raw); err != nil {
		return answer, fmt.Errorf("no attempt id for this land: %w", err)
	}
	fields := map[string]any{"words": words, "cwd": cwd, "session": chatSession(), "attempt": hex.EncodeToString(raw)}
	backoff := 100 * time.Millisecond
	again := landAgain{word: landNextWord(words)}
	for {
		c, err := sock.DialKey(socket, cliCallTimeout, key)
		if err != nil {
			if !again.sent && sock.NobodyListens(err) {
				if down := serverIsDown(socket); down != nil {
					return answer, down
				}
			}
			if again.dial(socket, err) {
				continue
			}
			return answer, again.end(err)
		}
		resp, err := c.Call(proto.Request{Op: "cli.run", Fields: fields}, cliCallTimeout)
		c.Close()
		if err != nil {
			if again.unanswered(err) {
				continue
			}
			return answer, again.end(err)
		}
		if !resp.OK {
			if resp.Error == "handler_deadline" && again.word != "undo" {
				again.since = time.Time{} // a front is there and works on it
				time.Sleep(jittered(backoff))
				if backoff *= 2; backoff > 2*time.Second {
					backoff = 2 * time.Second
				}
				continue
			}
			err := errors.New(resp.Text())
			if resp.Error == "handler_deadline" || again.sent {
				// It was handed over before, so this no is about the asking and not about the change.
				if again.unanswered(err) {
					continue
				}
			}
			return answer, again.end(err)
		}
		if err := json.Unmarshal(resp.Data, &answer); err != nil {
			return answer, fmt.Errorf("cli.run answer: %w", err)
		}
		return answer, nil
	}
}

// landNextWords are the words whose work an engine of its own does (fleetd-land), so it goes on when the front changes.
var landNextWords = []string{"enter", "undo", "read", "heads", "yes"}

// How long the next front is waited for, and the pause between two looks. A new version answers after 2 to 5 s.
var (
	landLostFor   = time.Minute
	landLostPause = 2 * time.Second
	landEnterWait = 100 * time.Second
)

func landEnterDry(args []string) bool {
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "--dry":
			return true
		case "--repo", "--because", "--message", "--request", "--code":
			i++
		}
	}
	return false
}

func landNextWord(words []string) string {
	if len(words) > 1 && words[0] == "land" && landIn(landNextWords, words[1]) {
		return words[1]
	}
	return ""
}

// landAgain says whether a question without an answer is asked once more. The engine does not do the same commit twice, nor a
// read; an undo asked twice could take out the next landing of its lane, so that is never sent again.
type landAgain struct {
	word  string // "" for every other word: never
	sent  bool   // some try went out, so the order may lie there
	since time.Time
}

func (a *landAgain) dial(socket string, err error) bool {
	return a.word != "" && (a.sent || sock.Restarting(socket, err)) && a.pause()
}

func (a *landAgain) unanswered(error) bool {
	a.sent = true
	return a.word != "" && a.word != "undo" && a.pause()
}

func (a *landAgain) pause() bool {
	if a.since.IsZero() {
		a.since = time.Now()
	}
	if time.Since(a.since) >= landLostFor {
		return false
	}
	time.Sleep(landLostPause)
	return true
}

func (a *landAgain) end(err error) error {
	if a.word == "" || !a.sent {
		return err
	}
	return &landLost{word: a.word, err: err}
}

// landLost is an order that may have been taken and whose answer no front has given.
type landLost struct {
	word string
	err  error
}

func (l *landLost) Error() string { return l.err.Error() }

// finish says what is known of it and gives the exit code: 0 where the log has the undo, else 3, as the front says "no answer
// yet" (fleetd-land words.rs). It is no refusal.
func (l *landLost) finish(args []string, logs map[string]int64) int {
	if l.word == "undo" {
		if out := landUndone(args[1:], logs); out != "" {
			fmt.Println(out)
			return 0
		}
	}
	fmt.Fprintln(os.Stderr, l.say())
	return 3
}

func (l *landLost) say() string {
	next := "If it was taken it stands in line, the work goes on, and its answer comes to you in the project's room. Next: the same words again; asked again it is not done twice"
	if l.word == "undo" {
		next = "It was sent once and the log of the landings does not have it yet. If it was taken, its answer comes to you in the project's room. Next: look at main before you ask again: asked twice, an undo can take out the next landing of the lane"
	}
	return fmt.Sprintf("fleet land %s: no answer yet: the front went away before it answered (%v). %s", l.word, l.err, next)
}

// landLogs is how long the log of each project's landings is now: what an undo does stands behind that.
func landLogs() map[string]int64 {
	sizes := map[string]int64{}
	global, err := envhome.GlobalDir()
	if err != nil {
		return sizes
	}
	found, _ := filepath.Glob(filepath.Join(global, "land", "*.jsonl"))
	for _, path := range found {
		if info, err := os.Stat(path); err == nil {
			sizes[path] = info.Size()
		}
	}
	return sizes
}

// landUndone waits for the row by which exactly this undo (its WHY, as the front joins it) took a change out, and says it.
// "" when none came in landLostFor.
func landUndone(args []string, logs map[string]int64) string {
	// Mirror next_undo and stand::plain_undo. Preview and withdrawal never take a change out.
	words := []string{}
	seenRepo := false
options:
	for i := 0; i < len(args); i++ {
		switch args[i] {
		case "--":
			words = append(words, args[i+1:]...)
			break options
		case "--repo":
			if seenRepo || i+1 == len(args) || args[i+1] == "--" {
				return ""
			}
			seenRepo = true
			i++
		case "--read-first":
			continue
		default:
			if strings.HasPrefix(args[i], "--") {
				return ""
			}
			words = append(words, args[i])
		}
	}
	if len(words) < 2 || strings.HasPrefix(words[0], "-") {
		return ""
	}
	why := strings.Join(words[1:], " ")
	if strings.TrimSpace(why) == "" {
		return ""
	}
	for until := time.Now().Add(landLostFor); ; time.Sleep(landLostPause) {
		for path, from := range logs {
			if out := landTakenOut(path, from, why); out != "" {
				return out
			}
		}
		if time.Now().After(until) {
			return ""
		}
	}
}

func landTakenOut(path string, from int64, why string) string {
	f, err := os.Open(path)
	if err != nil {
		return ""
	}
	defer f.Close()
	if _, err := f.Seek(from, io.SeekStart); err != nil {
		return ""
	}
	rows, _ := io.ReadAll(f)
	for _, line := range bytes.Split(rows, []byte("\n")) {
		if !bytes.Contains(line, []byte("\"taken_out\"")) {
			continue
		}
		var row struct {
			Event struct {
				Out struct {
					Change, Commit string
					Because        struct{ Word struct{ Why string } }
				} `json:"taken_out"`
			}
		}
		if json.Unmarshal(line, &row) == nil && row.Event.Out.Because.Word.Why == why {
			return fmt.Sprintf("%s is out of main by %s (read from %s: the front went away before it answered)", row.Event.Out.Change, row.Event.Out.Commit, path)
		}
	}
	return ""
}

func landServiceServes(args []string) bool {
	if len(args) > 0 && landIn(landServiceSubs, args[0]) {
		return true
	}
	if len(args) > 0 && landIn(landServiceElsewhere, args[0]) {
		return false
	}
	for i, a := range args {
		if name, _, _ := strings.Cut(a, "="); landIn(landServiceElsewhereFlags, name) {
			if name == "--fix" && i > 0 && args[0] == "read" {
				continue
			}
			return false
		}
	}
	return true
}
