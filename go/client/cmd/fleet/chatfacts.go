package main

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
)

// chatClientFacts is what only the calling process knows: its working directory, the model
// family its launch stamped, and a native sidechain's label. Fleetd takes them as one field, so
// a new fact touches this function and the part that reads it. None of them authorizes anything.
func chatClientFacts() map[string]any {
	facts := map[string]any{}
	if cwd, err := os.Getwd(); err == nil {
		facts["cwd"] = cwd
	}
	if v := os.Getenv("FLEET_MODEL_FAMILY"); v != "" {
		facts["family"] = v
		facts["backend"] = os.Getenv("FLEET_MODEL_BACKEND")
	}
	if os.Getenv("FLEET_SHA_GUARD_SKIP") != "" {
		facts["sha_skip"] = true
	}
	if label := chatSidechainLabel(); label != "" {
		facts["label"] = label
	}
	return facts
}

// chatSidechainLabel reads the native carrier its hook set for one direct child. A stale session
// or a restricted config is no context, as in the old `subaddress.context`.
func chatSidechainLabel() string {
	if os.Getenv("FLEET_NATIVE_SIDECHAIN_DIRECT") != "1" || os.Getenv("CLAUDE_CODE_RESTRICT_PERSONAL_CONFIG") != "" {
		return ""
	}
	var carrier struct {
		SessionID string `json:"session_id"`
		Label     string `json:"label"`
	}
	if err := json.Unmarshal([]byte(os.Getenv("FLEET_NATIVE_SIDECHAIN")), &carrier); err != nil {
		return ""
	}
	if carrier.SessionID == "" || carrier.SessionID != chatSession() {
		return ""
	}
	return carrier.Label
}

// chatWaitDown asks fleetd to retire a seat's waits and arm nothing: `seat`'s, or the caller's own when it is "". Another seat's goes
// by name in chat.wait_down's `seat`, which fleetd lets only seats.manage ask; a fleetd that doesn't take the field refuses it aloud.
// `waiter` (PID:START) keys the stop to one waiter: fleetd retires only the parked wait of that exact process incarnation, under the
// lock a wait registers under, and nothing when that one is not parked; the seat's own stop is then not taken.
func chatWaitDown(sockPath, keyFile, seat, waiter string) {
	fields := map[string]any{}
	if seat != "" {
		fields["seat"] = seat
	}
	if named, ok := chatWaiterField(waiter); ok {
		fields["waiter"] = named
	}
	resp, err := callOp(sockPath, keyFile, 5*time.Second, proto.Request{Op: "chat.wait_down", Fields: fields})
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleetc:", err)
		os.Exit(2)
	}
	if !resp.OK {
		fmt.Fprintln(os.Stderr, "fleetc:", resp.Text())
		os.Exit(2)
	}
	data, err := chatAnswerOf(resp)
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleetc:", err)
		os.Exit(2)
	}
	chatPrint(data)
}

// chatOtherSeat is `seat` when it names a seat other than the one the caller's key proves (session.whoami), else "". A key waits only
// as its own seat, so `--replace --seat S` or `--down --seat S` for another S takes S's waits down by name instead of rotating the
// caller's own (11-08: the example seat's `--replace --seat <project seat>` rotated the example seat's beacon, since the name was never sent).
func chatOtherSeat(sockPath, keyFile, seat string) (string, error) {
	if seat == "" {
		return "", nil
	}
	resp, err := chatRetry(sockPath, keyFile, 5*time.Second, chatPatience, proto.Request{Op: "session.whoami", Fields: map[string]any{}})
	if err != nil {
		return "", err
	}
	if !resp.OK {
		return "", errors.New(resp.Text())
	}
	var who struct {
		Name string `json:"name"`
	}
	if err := json.Unmarshal(resp.Data, &who); err != nil {
		return "", fmt.Errorf("session.whoami answer: %w", err)
	}
	if who.Name == "" {
		return "", errors.New("session.whoami named no seat for this key")
	}
	if strings.EqualFold(who.Name, seat) {
		return "", nil
	}
	return seat, nil
}

// chatWaitUnreachable is why this wait can never reach a fleetd, or "": no socket path, or no seat key that loads. The wait loop rides
// out a fleetd that isn't answering, and these never heal by waiting, so a wait that met one looped on it to its bound, which with no
// --timeout is never, holding no call any fleetd could answer superseded (11-08: a project seat's waiter 3152608, with no
// FLEETD_KEY_FILE, stood 5 h 20 m through move_seat's notice and wait_down and failed the release census).
func chatWaitUnreachable(sockPath, keyFile string) string {
	if sockPath == "" && sock.Resolve() == "" {
		return "fleet chat wait: no fleetd socket path (set FLEETD_SOCK), so no fleetd could ever hold this wait"
	}
	if keyFile == "" {
		keyFile = os.Getenv("FLEETD_KEY_FILE")
	}
	if keyFile == "" {
		return "fleet chat wait: no seat key (pass --key-file or set FLEETD_KEY_FILE), so no fleetd could ever hold this wait"
	}
	if _, err := seatkey.Load(keyFile); err != nil {
		return "fleet chat wait: " + err.Error() + ", so no fleetd could ever hold this wait"
	}
	return ""
}

// chatWaitFolded is the wait spellings this tree does not serve, its live path, and the sentence that names it (FEATURES.md's
// consolidate rows for the three, docs/needs.md need 10). One line each, so tests/test_chat_wait_fold.py can read the table the
// client refuses from and hold every FEATURES row to it.
//
// live is the path as a seat reads it, and the FEATURES row for that flag must carry that word; why is the refusal's own sentence.
var chatWaitFolded = []struct{ flag, live, why string }{
	{"--any", "--ambient", "use --ambient, which wakes on home-room chatter as well as rows addressed to you"},
	{"--per-row", "chat read", "a wait wakes on the next row and fleet chat read shows each one, so a stream is a loop of the one wait"},
	{"--on-behalf", "room mention", "a room mention wakes the named seat through its own wait, so no seat arms another's"},
}

// chatWaitFoldText is the one refusal line for a folded wait spelling, or "" when no word in args is one.
//
// It scans every word, not only the flags before a positional: each folded flag is a boolean, so `--any` after `--seat a` or after
// `--` is still Go's flag package's to read or its positional text, and either way this client has no such flag to serve. The
// line therefore always names the live path, never "flag provided but not defined" and never a silent ignore.
func chatWaitFoldText(args []string) string {
	for _, arg := range args {
		if arg == "--" {
			break
		}
		name := strings.TrimLeft(arg, "-")
		if name == "" || name == arg { // `--` alone, or a positional: neither is a flag
			continue
		}
		name, _, _ = strings.Cut(name, "=")
		for _, fold := range chatWaitFolded {
			// `=true` and `=false` alike: this client has no such flag, so a seat that types one learns where the live path is.
			if "--"+name == fold.flag {
				return "fleet chat wait: " + fold.flag + " is not served here: " + fold.why
			}
		}
	}
	return ""
}

// chatWaiterField is chat.wait_down's `waiter` of `fleet chat wait --down --waiter PID:START`: a waiter as a census record names
// it, its process and that process's start time, which no later process wearing the pid shares. (nil, false) when the text is not that.
func chatWaiterField(waiter string) (map[string]any, bool) {
	pidText, startText, found := strings.Cut(waiter, ":")
	if !found {
		return nil, false
	}
	pid, err := strconv.Atoi(pidText)
	start, err2 := strconv.Atoi(startText)
	if err != nil || err2 != nil || pid < 1 || start < 0 {
		return nil, false
	}
	return map[string]any{"pid": pid, "start": start}, true
}

// chatWaitRefusal is why these wait flags can't go together, or "": the old door's sentences.
func chatWaitRefusal(seen map[string]bool, seat, waiter string) string {
	if seen["waiter"] && !seen["down"] {
		return "fleet chat wait: --waiter requires --down — it names the one waiter that stop is keyed to"
	}
	if seen["waiter"] {
		if _, ok := chatWaiterField(waiter); !ok {
			return "fleet chat wait: --waiter is PID:START, a waiter's process id and its start time as a census record names them"
		}
	}
	if seen["down"] {
		for _, clash := range []string{"follow", "once", "ambient", "timeout", "replace"} {
			if seen[clash] {
				return "fleet chat wait: --down arms nothing — it cannot take --" + clash
			}
		}
	}
	if seen["replace"] && seat == "" {
		return "fleet chat wait: --replace requires --seat S so the process proves whose beacon it may rotate"
	}
	if seen["once"] && !seen["follow"] {
		return "fleet chat wait: explicit --once requires --follow — omit both flags for the default one-shot"
	}
	return ""
}

// chatNoReaderText is fleetd's no_reader sentence (fleetd/chatread/ops.py NO_READER), said by the client for what it sees on its own fd 1.
func chatNoReaderText(seat, why string, follow bool) string {
	if seat == "" {
		seat = "<your seat>"
	}
	arm := "Bash(command: \"fleet chat wait --seat " + seat + "\", run_in_background: true)"
	if follow {
		arm = "Monitor(command: \"fleet chat wait --seat " + seat + " --follow\")"
	}
	return "fleet chat wait for " + seat + ": nothing reads this wait's output (" + why + "), so a row it rang would reach no one. " +
		"It took no row and every row stays unread. Arm it as a tool call's own background task, never a shell `&`, `nohup` or a redirect: " + arm
}
