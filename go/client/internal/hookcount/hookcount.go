// The state root derives from the socket path exactly as
// sock.AuthTokenPath's does: the socket is canonically
// <state_root>/run/fleetd.sock, so the root is its grandparent directory.
// A noncanonical --sock derives whatever grandparent it has; every failure
// on this path is silent and NEVER changes the hook verb's exit code,
// stdout or stderr contract.
//
// The file is bounded and rotated with built-in constants: a 1 MiB live
// file cap (DefaultMaxBytes) and 2 rotated backups (DefaultGenerations —
// live + .1 + .2). `fleet hooks unanswered` (fleet/hookunanswered.py) is
// the reader.
package hookcount

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"time"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/ownkey"
	"github.com/akapug/fleet/client/internal/sock"
)

const (
	// DefaultMaxBytes and DefaultGenerations are the built-in counter cap
	// and rotation backup count.
	DefaultMaxBytes    int64 = 1024 * 1024
	DefaultGenerations       = 2

	fileName = "hooks-unanswered.jsonl"
)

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
	// FrontGeneration is the terminal call's peer; dial misses and older peers may have none.
	FrontGeneration *sock.FrontGeneration `json:"front_generation,omitempty"`
	AnsweredBy     string `json:"answered_by,omitempty"`
	HandbackReason string `json:"handback_reason,omitempty"`
}

// source is the front holding this process's hook call and the native front's hand-back reason (Source).
var source struct {
	sync.Mutex
	by, handback string
}

// Source names the front holding this process's hook call now and why the native front handed it back, when it did:
// every row written after carries both. The caller's kill handler writes from another goroutine, hence the lock.
func Source(answeredBy, handbackReason string) {
	source.Lock()
	defer source.Unlock()
	source.by, source.handback = answeredBy, handbackReason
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

// seatName is the caller's seat, resolved through rename lineage and checked by the hook command's own rule.
func seatName(sockPath string) string {
	name := os.Getenv(seatEnv)
	if name == "" || name == "." || name == ".." || strings.Contains(name, "/") || len(name) > 128 {
		return ""
	}
	if sockPath != "" {
		if resolved := ownkey.CurrentName(ownkey.GlobalFromState(sock.StateRoot(sockPath)), name); resolved != name {
			return resolved
		}
	}
	if global, err := envhome.GlobalDir(); err == nil {
		return ownkey.CurrentName(global, name)
	}
	return name
}

// Append records one hook NO ANSWER for the socket path the call used.
// It returns nothing and never fails the caller: every error inside is
// swallowed and a panic is recovered — the hook contract's exit/stdout/
// stderr bytes belong to the caller, not to this file.
func Append(sockPath, event, why string) {
	AppendDetail(sockPath, event, why, "")
}

// AppendDetail is Append plus the ok:false response's detail member —
// recorded verbatim when the server sent one. An empty detail writes
// the same row Append would.
func AppendDetail(sockPath, event, why, detail string) {
	AppendFromFront(sockPath, event, why, detail, nil)
}

// AppendFromFront records a miss with optional attribution to the connected peer.
func AppendFromFront(sockPath, event, why, detail string, front *sock.FrontGeneration) {
	defer func() { _ = recover() }()
	rec := record{Event: event, TS: time.Now().UnixMilli(), Why: why, Detail: detail, Seat: seatName(sockPath), Tool: tool, FrontGeneration: front}
	source.Lock()
	rec.AnsweredBy, rec.HandbackReason = source.by, source.handback
	source.Unlock()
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

// maxBytesCap is the live counter byte bound (DefaultMaxBytes in production;
// overridden in white-box unit tests to exercise rotation without writing 1 MiB).
var maxBytesCap int64 = DefaultMaxBytes

// bounds returns the built-in counter byte cap and generation count.
func bounds(_ string) (maxBytes int64, generations int) {
	return maxBytesCap, DefaultGenerations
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
