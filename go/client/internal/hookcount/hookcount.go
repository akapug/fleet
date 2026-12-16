// Package hookcount is the compiled client's own count of hook NO ANSWER
// exits — the "counted loudly" half of the hook contract (ACT
// fd09a5ad5cff). Only the client knows nothing answered: fleetd may be
// down, and the counter must not need it. On each of runHook's three
// NO ANSWER exits the client appends ONE JSON line to
// <state_root>/hooks-unanswered.jsonl — no socket, no process, no parse
// beyond the record's own marshal.
//
// The state root derives from the socket path exactly as
// sock.AuthTokenPath's does: the socket is canonically
// <state_root>/run/fleetd.sock, so the root is its grandparent directory.
// A noncanonical --sock derives whatever grandparent it has; every failure
// on this path is silent and NEVER changes the hook verb's exit code,
// stdout or stderr contract.
//
// The file is bounded and rotated as SETTINGS, read on the miss path only
// (never on the hot ok:true path). Two files answer, in precedence order:
// <state_root>/settings-overrides.json — fleetd's own overrides envelope
// {"version": N, "values": {key: value}} — then <state_root>/settings.json,
// fleet's flat {key: value} override (the fleetd state root IS
// <fleet home>/_global, where fleet/settings.py override_path lives).
// Keys hooks.unanswered.max_bytes (named default 1 MiB) and
// hooks.unanswered.generations (named default 2 rotated backups — live + 2).
// Any read/parse/type failure at a layer falls through to the next; total
// failure answers the named defaults. `fleet hooks unanswered`
// (fleet/hookunanswered.py) is the reader.
package hookcount

import (
	"encoding/json"
	"math"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/sock"
)

const (
	// DefaultMaxBytes and DefaultGenerations are the named defaults the
	// settings keys fall back to — the same values the
	// fleet/defaults/settings.d entries ship.
	DefaultMaxBytes    int64 = 1024 * 1024
	DefaultGenerations       = 2

	// maxGenerations bounds the generations value settings may ask for:
	// the number feeds a rename loop, so an absurd hand-edit costs the
	// named default, not a billion renames.
	maxGenerations = 16

	fileName       = "hooks-unanswered.jsonl"
	settingsFlat   = "settings.json"
	settingsFolded = "settings-overrides.json"
)

// record is one line of hooks-unanswered.jsonl. Detail rides only the
// ok:false path — the response's own "detail" member when the server
// sent one (ACT 040d19ce00fb: hook_unavailable's why, hook_deadline's
// overrun, hook_failed's stderr tail); the transport misses have no
// detail to carry and the member stays absent.
//
// Seat is the caller's FLEET_CHAT_NAME, the name a rendered hook command
// already routes on (scripts/deploy.py `_front_hook_command`), so a reader
// can tell one seat's misses from the fleet's: `fleet seat doctor` keys its
// unanswered-hooks check on it, and until the client wrote it every row
// read UNKNOWN there, "name no seat" (task/12137, 11-14: a seat's pane full
// of misses that were the whole fleet's queue). A name the hook command
// itself would not route on ("", ".", "..", one with a "/") stays absent.
type record struct {
	Event  string `json:"event"`
	TS     int64  `json:"ts"`
	Why    string `json:"why"`
	Detail string `json:"detail,omitempty"`
	Seat   string `json:"seat,omitempty"`
	// Tool is the payload's tool_name (Tool), so a reader can tell which call a row let through. Absent for an event
	// that names no tool.
	Tool string `json:"tool,omitempty"`
	// WaitedMs is how long the call had run when it was counted (Begin), so a row says whether the call was let
	// through at once or after the caller's whole patience. Absent where the process never said when it began.
	WaitedMs *int64 `json:"waited_ms,omitempty"`
}

// tool is the tool this process's hook call gates (Tool); empty, rows carry none.
var tool string

// Tool names the tool this process's hook call gates: every row it writes after carries it.
func Tool(name string) {
	if len(name) <= 128 {
		tool = name
	}
}

// began is when this process's hook call began (Begin); zero, rows carry no waited_ms.
var began time.Time

// Begin marks when this process's hook call began: every row it writes after says how long the call had waited.
func Begin(at time.Time) { began = at }

// seatEnv is the variable the seat's name rides in; a var so a test can point it elsewhere.
var seatEnv = "FLEET_CHAT_NAME"

// seatName is the caller's seat, by the hook command's own rule for a name it routes on.
func seatName() string {
	name := os.Getenv(seatEnv)
	if name == "" || name == "." || name == ".." || strings.Contains(name, "/") || len(name) > 128 {
		return ""
	}
	return name
}

// Append records one hook NO ANSWER for the socket path the call used.
// It returns nothing and never fails the caller: every error inside is
// swallowed and a panic is recovered — the hook contract's exit/stdout/
// stderr bytes belong to the caller, not to this file.
func Append(sockPath, event, why string) {
	write(sockPath, event, why, "")
}

// AppendDetail is Append plus the ok:false response's detail member —
// recorded verbatim when the server sent one. An empty detail writes
// the same row Append would.
func AppendDetail(sockPath, event, why, detail string) {
	write(sockPath, event, why, detail)
}

func write(sockPath, event, why, detail string) {
	defer func() { _ = recover() }()
	rec := record{Event: event, TS: time.Now().UnixMilli(), Why: why, Detail: detail, Seat: seatName(), Tool: tool}
	if !began.IsZero() {
		ms := time.Since(began).Milliseconds()
		rec.WaitedMs = &ms
	}
	_ = appendMiss(sockPath, rec)
}

func appendMiss(sockPath string, rec record) error {
	if sockPath == "" {
		return nil
	}
	root := sock.StateRoot(sockPath)
	line, err := json.Marshal(rec)
	if err != nil {
		return err
	}
	line = append(line, '\n')
	maxBytes, generations := bounds(root)
	if int64(len(line)) > maxBytes {
		return nil // one record can never fit the bound; drop it
	}
	dest := filepath.Join(root, fileName)
	return withLock(filepath.Join(root, fileName+".lock"), func() error {
		var size int64
		if st, err := os.Stat(dest); err == nil {
			size = st.Size()
		}
		if size+int64(len(line)) > maxBytes {
			rotate(dest, generations)
		}
		f, err := os.OpenFile(dest, os.O_WRONLY|os.O_APPEND|os.O_CREATE, 0o600)
		if err != nil {
			return err
		}
		defer f.Close()
		_, err = f.Write(line)
		return err
	})
}

// bounds resolves the two counter settings for one miss. Each layer —
// fleetd's overrides envelope, then fleet's flat override — answers a key
// only when it reads, parses and type-checks; anything less falls through
// to the named default.
func bounds(root string) (maxBytes int64, generations int) {
	maxBytes, generations = DefaultMaxBytes, DefaultGenerations
	over := readOverrides(root)
	flat := readFlat(root)
	if n, ok := pickInt(over, flat, "hooks.unanswered.max_bytes"); ok {
		maxBytes = n
	}
	if n, ok := pickInt(over, flat, "hooks.unanswered.generations"); ok &&
		n <= maxGenerations {
		generations = int(n)
	}
	return maxBytes, generations
}

// readOverrides reads fleetd's own overrides envelope
// {"version": N, "values": {key: value}}; any failure reads as absent.
func readOverrides(root string) map[string]json.RawMessage {
	raw, err := os.ReadFile(filepath.Join(root, settingsFolded))
	if err != nil {
		return nil
	}
	var doc struct {
		Values map[string]json.RawMessage `json:"values"`
	}
	if err := json.Unmarshal(raw, &doc); err != nil {
		return nil
	}
	return doc.Values
}

// readFlat reads fleet's flat {key: value} override; any failure reads as
// absent.
func readFlat(root string) map[string]json.RawMessage {
	raw, err := os.ReadFile(filepath.Join(root, settingsFlat))
	if err != nil {
		return nil
	}
	var doc map[string]json.RawMessage
	if err := json.Unmarshal(raw, &doc); err != nil {
		return nil
	}
	return doc
}

// pickInt resolves one key: the overrides envelope's value wins, then the
// flat override's, each only when it is a positive integer. A layer that
// lacks the key — or carries it wrongly typed — falls through to the next.
func pickInt(over, flat map[string]json.RawMessage, key string) (int64, bool) {
	for _, doc := range []map[string]json.RawMessage{over, flat} {
		if raw, ok := doc[key]; ok {
			if n, ok := settingInt(raw); ok {
				return n, true
			}
		}
	}
	return 0, false
}

// settingInt admits only a positive JSON integer. Floats, strings, bools,
// zero and negatives are type failures, not values.
func settingInt(raw json.RawMessage) (int64, bool) {
	var v any
	if err := json.Unmarshal(raw, &v); err != nil {
		return 0, false
	}
	f, ok := v.(float64)
	if !ok || f != math.Trunc(f) || f < 1 || f > 1<<53 {
		return 0, false
	}
	return int64(f), true
}

// rotate shifts live -> .1 -> .2 ... -> .generations, dropping the oldest
// backup. Best effort: a lost or failed rename is telemetry loss, never an
// error the caller sees.
func rotate(dest string, generations int) {
	for n := generations; n >= 2; n-- {
		os.Rename(dest+"."+strconv.Itoa(n-1), dest+"."+strconv.Itoa(n))
	}
	os.Rename(dest, dest+".1")
}

// withLock runs fn under a best-effort exclusive nonblocking flock on
// lockPath — concurrent hook misses share the counter file. No lock file,
// a held lock or a platform without flock all mean "proceed unlocked";
// the bound is telemetry, not a ledger.
func withLock(lockPath string, fn func() error) error {
	f, err := os.OpenFile(lockPath, os.O_CREATE|os.O_RDWR, 0o600)
	if err != nil {
		return fn()
	}
	locked := tryLock(f)
	err = fn()
	if locked {
		unlock(f)
	}
	f.Close()
	return err
}
