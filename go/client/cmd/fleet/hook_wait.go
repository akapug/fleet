package main

// The wait fleet holds for an agent itself (setting chat.hook_wait). Claude Code runs `fleetc hook --wait` beside the session at
// its start and at each prompt (fleetd-seats seathooks.rs `HookLine::waits`), so no agent spends a step on a wait.
//
// It is the same `fleet chat wait`, in this same process: one for a seat, the newest in the place of the one before, seen by
// every reader of a seat's waits. `--hook` changes where its rows go and when it gives up. They go into the session's own inbox
// (CLAUDE_CODE_MESSAGING_SOCKET), which takes a message of the session's own child with no setting, shows it between two steps
// of a turn or as a new turn, and leaves the process standing for the next. A session without an inbox, or whose inbox showed
// nothing, gets the line on the hook's stderr instead: the wait ends, and the turn that opens starts the next one.

import (
	"encoding/json"
	"hash/fnv"
	"io"
	"net"
	"os"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

const (
	// hookWaitRang is the exit status of a wait with a message; the hook's line makes it the 2 that opens a turn. Any other way
	// to end, a usage error's 2 among them, opens none.
	hookWaitRang = 75
	// hookWaitLife is a little less than the `timeout` of the hook's row, past which Claude Code stops it in silence.
	hookWaitLife  = 24*time.Hour - 5*time.Minute
	hookWaitUntil = "FLEET_HOOK_WAIT_UNTIL"
	hookWaitAgain = 30 * time.Second
	// hookInboxAsk is how often the wait tells fleetd that a ring is still on its way, and hookInboxIdle how long the inbox may
	// show nothing at a session whose turn is over, a compaction's minutes included, before the ring goes the other way.
	hookInboxAsk  = 5 * time.Second
	hookInboxIdle = 2 * time.Minute
	// hookInboxLead begins every ring in the inbox (fleetd-chat wake.rs inbox_lead).
	hookInboxLead = "[fleet chat inbox "
	// hookInboxOpen and hookInboxClose stand around a ring in the inbox: Claude Code's own frame for a message of another
	// session, which it shows as one dim line, not whole and like typing. Each stands on its own line, else the window shows the
	// tags (2.1.358). No `from` and no `from-mode`: there is no session to answer and no mode to claim (wake.rs hook_wake).
	hookInboxOpen  = "<cross-session-message from-name=\"Fleet\">\n"
	hookInboxClose = "\n</cross-session-message>"
)

// hookShowsRing says whether a prompt is the one that shows a ring: framed, or bare from a wait of the release before.
func hookShowsRing(prompt string) bool {
	return strings.HasPrefix(strings.TrimPrefix(prompt, hookInboxOpen), hookInboxLead)
}

// runHookWait becomes the seat's wait, or ends at once: outside a seat, for a helper, and for a program that only reads Claude
// Code's settings file too (Grok names its event twice) and would stand still until the wait ends.
func runHookWait(sockPath string) {
	seat := strings.TrimSpace(os.Getenv("FLEET_CHAT_NAME"))
	call := hookWaitCall(os.Stdin)
	session, exe := call.Session, ownExecutable()
	if seat == "" || strings.HasPrefix(seat, "-") || session == "" || exe == "" || !hookWaitAlone(call) {
		return
	}
	argv := []string{"fleet", "chat", "wait", "--seat", seat, "--replace", "--bundle", "600", "--hook"}
	if sockPath != "" {
		argv = append(argv, "--sock", sockPath)
	}
	os.Setenv("CLAUDE_CODE_SESSION_ID", session)
	os.Setenv(hookWaitUntil, strconv.FormatInt(time.Now().Add(hookWaitLife).Unix(), 10))
	_ = syscall.Exec(exe, argv, os.Environ())
}

type hookWaitPayload struct {
	Event   string `json:"hook_event_name"`
	Session string `json:"session_id"`
	Source  string `json:"source"`
	Prompt  string `json:"prompt"`
	Agent   string `json:"agent_id"`
	Grok    string `json:"hookEventName"`
}

// hookWaitCall is the payload when Claude Code opens a turn or a session of the agent itself, else one without a session.
func hookWaitCall(stdin io.Reader) hookWaitPayload {
	var call hookWaitPayload
	if json.NewDecoder(stdin).Decode(&call) != nil || call.Agent != "" || call.Grok != "" {
		return hookWaitPayload{}
	}
	if call.Event != "SessionStart" && call.Event != "UserPromptSubmit" {
		return hookWaitPayload{}
	}
	call.Session = strings.TrimSpace(call.Session)
	return call
}

// hookWaitAlone says whether this process is to be the session's wait. The one that is holds a byte of one file locked, the
// session's own, and the kernel frees it with the process. A prompt leaves a standing wait alone, and tells it when it is the
// prompt that shows a ring. A session's start ends the one before it: that was of the process the session ran in until now.
func hookWaitAlone(call hookWaitPayload) bool {
	path := chatPrintedRingPath("/hook-wait")
	if path == "" || os.MkdirAll(filepath.Dir(path), 0o700) != nil {
		return true
	}
	fd, err := syscall.Open(path, syscall.O_RDWR|syscall.O_CREAT, 0o600) // not closed on exec: the wait keeps the lock
	if err != nil {
		return true
	}
	at := fnv.New64a()
	at.Write([]byte(call.Session))
	byteOf := func(kind int16) *syscall.Flock_t {
		return &syscall.Flock_t{Type: kind, Whence: io.SeekStart, Start: int64(at.Sum64() >> 2), Len: 1}
	}
	for try := 0; try < 100; try++ {
		if syscall.FcntlFlock(uintptr(fd), syscall.F_SETLK, byteOf(syscall.F_WRLCK)) == nil {
			return true
		}
		held := byteOf(syscall.F_WRLCK)
		if syscall.FcntlFlock(uintptr(fd), syscall.F_GETLK, held) != nil || held.Type == syscall.F_UNLCK || held.Pid <= 1 {
			time.Sleep(20 * time.Millisecond)
			continue
		}
		if call.Event == "UserPromptSubmit" || call.Source == "compact" {
			if hookShowsRing(call.Prompt) {
				syscall.Kill(int(held.Pid), syscall.SIGCONT)
			}
			return false
		}
		if try == 0 {
			syscall.Kill(int(held.Pid), syscall.SIGTERM)
		}
		time.Sleep(20 * time.Millisecond)
	}
	return true
}

// hookInbox is the session's inbox: where it listens, its key, and the news that a prompt showed a ring.
type hookInbox struct {
	path, key string
	shown     chan os.Signal
}

// hookInboxOf is the inbox of the session this wait stands in, nil when Claude Code gave none.
func hookInboxOf() *hookInbox {
	path := os.Getenv("CLAUDE_CODE_MESSAGING_SOCKET")
	if !filepath.IsAbs(path) {
		return nil
	}
	in := &hookInbox{path: path, key: os.Getenv("CLAUDE_CODE_MESSAGING_TOKEN"), shown: make(chan os.Signal, 1)}
	signal.Notify(in.shown, syscall.SIGCONT)
	return in
}

// put writes one message into the inbox. Claude Code answers nothing there: that it was shown, its prompt tells.
func (in *hookInbox) put(text string) error {
	select {
	case <-in.shown:
	default:
	}
	// A row that holds the closing tag itself ends no frame.
	text = strings.ReplaceAll(text, strings.TrimSpace(hookInboxClose), "<\\/cross-session-message>")
	conn, err := net.DialTimeout("unix", in.path, 5*time.Second)
	if err != nil {
		return err
	}
	defer conn.Close()
	conn.SetDeadline(time.Now().Add(10 * time.Second))
	lines := json.NewEncoder(conn)
	lines.SetEscapeHTML(false)
	if in.key != "" {
		if err := lines.Encode(map[string]string{"type": "auth", "token": in.key}); err != nil {
			return err
		}
	}
	return lines.Encode(map[string]any{"type": "user", "message": map[string]string{"role": "user", "content": hookInboxOpen + text + hookInboxClose}})
}

// waitShown stands until a prompt showed the message: true. False when no turn has run for hookInboxIdle and none showed it, as
// when the person at the window holds messages back. Until then `onItsWay` is asked every hookInboxAsk whether a turn runs.
func (in *hookInbox) waitShown(onItsWay func() (turnRuns bool)) bool {
	idle, most := time.Now(), envMs("FLEET_HOOK_INBOX_IDLE_MS", hookInboxIdle)
	for {
		if onItsWay() {
			idle = time.Now()
		}
		if chatWaitNoReader() != "" || time.Since(idle) >= most {
			return false
		}
		select {
		case <-in.shown:
			return true
		case <-time.After(min(hookInboxAsk, most)):
		}
	}
}

// hookWaitStdout holds the hook's own stdout: a file nothing holds is closed by Go's collector, and a wait whose stdout is
// closed takes its session for gone (chatWaitNoReader) and ends without a word, a message in its hand.
var hookWaitStdout *os.File

// hookWaitQuiet keeps the hook's stderr for the one line that opens the turn and sends all else a wait says nowhere.
func hookWaitQuiet() *os.File {
	hookWaitStdout = os.Stdout
	wake := os.Stderr
	if null, err := os.OpenFile(os.DevNull, os.O_WRONLY, 0); err == nil {
		os.Stdout, os.Stderr = null, null
	}
	return wake
}

// hookWaitEnd is when this wait ends by itself: the time it began with, which it keeps when it goes over to another release.
func hookWaitEnd() time.Time {
	if at, err := strconv.ParseInt(os.Getenv(hookWaitUntil), 10, 64); err == nil {
		return time.Unix(at, 0)
	}
	return time.Now().Add(hookWaitLife)
}

// hookWaitRefused is an answer that no later call changes for this session: the setting leaves the seat out, or another
// session is the seat's. Every other refusal (a rest, a key or a roster not yet there) passes, and the wait asks again.
func hookWaitRefused(resp proto.Response) bool {
	return resp.Error == "hook_wait_off" || resp.Error == "keeper_session"
}
