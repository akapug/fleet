package main

// A fold's fallback answer on a NO ANSWER. A fold whose PreCompact or SessionStart(compact/resume) fleetd did not answer
// reached the fresh context with nothing of fleet's: no pinned rules, no recovery pointer, and none of the owner's own
// words, which a fold exists to carry verbatim (12-01: one lead seat missed PreCompact six times and SessionStart twice in
// an afternoon; fleet-wide 92 PreCompact and 12 SessionStart misses). The client cannot ask fleetd then, so fleetd keeps
// the answer on disk ahead of time, beside the always-hold denials (holds.go): written for every power-compact session at
// the front's start and after each answered PreCompact, and refreshed on each answered prompt
// (fleetd/hooks/compaction.py seed_carries, publish_carry, publish_fallback; with no Python front attached,
// rust/crates/fleetd-hooks/src/powercompact.rs, at each answered PreCompact and prompt of a power-compact session):
//
//	<state root>/hook-carry/<session>.txt        the pinned-rules restore and the recovery pointer
//	<state root>/hook-carry/<session>.owner.txt  the owner-words carry: the inline block powercompact delivers, naming the
//	                                             overflow file that holds every owner word in full
//
// A miss prints them: SessionStart(compact) both, SessionStart(resume) the rules (its transcript still holds the words),
// and PreCompact the owner words as compaction instructions, which Claude Code hands the summarizer from a hook's exit-0
// stdout (its newCustomInstructions, cut at 10,000 characters). A read, never a wait. Each miss's counter row names what
// the fold carried: "carry=owner NB" with the owner words' bytes, "carry=rules-only" for a compaction that got the rules
// and none of the owner's words, "carry=none". An owner file that is there and blank is fleetd's mark that the words are
// OWED and not yet published (a power-compact session whose transcript it has not finished reading): a fold that meets one
// carried less than the seat is promised, and is counted in a row of its own (carryOwedWhy), so the readings tell that
// hole from a plain seat's rules-only fold (12-01 22:34Z: a lead seat's first fold after a restart printed the rules
// alone, and the row read like any other deadline miss).

import (
	"encoding/json"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/sock"
)

// carryDir is fleetd/hooks/compaction.py's FALLBACK_DIR; carryOwnerSuffix its OWNER_SUFFIX.
const (
	carryDir         = "hook-carry"
	carryOwnerSuffix = ".owner.txt"
)

// carryOwedWhy is the counter row's reason for a fold that met an owner file marked owed.
const carryOwedWhy = "fold_owner_words_owed"

// carryScoresPath is fleetd/hooks/powercompact.py's store and SCORES_FILE under the state root: one row per fold.
var carryScoresPath = []string{".state", "powercompact", "scores.jsonl"}

// carryMaxBytes bounds each file a miss prints: fleetd bounds the pair by powercompact's inline cap, far below this. A file
// past it is not printed, and the counter row says so.
const carryMaxBytes = 16 << 10

// carrySession is compaction.py's _FALLBACK_SID: a session id that is one plain file name.
var carrySession = regexp.MustCompile(`^[A-Za-z0-9._-]{1,128}$`)

// foldKind is the fold a missed call belongs to: "compact" or "resume" for a SessionStart, "precompact" for a PreCompact,
// "" for any other call.
func foldKind(event string, payload []byte) (kind, session string) {
	if event != "SessionStart" && event != "PreCompact" {
		return "", "" // the common miss: no payload parse
	}
	var head struct {
		Source  string `json:"source"`
		Session string `json:"session_id"`
	}
	_ = json.Unmarshal(payload, &head)
	switch {
	case event == "SessionStart" && (head.Source == "compact" || head.Source == "resume"):
		return head.Source, head.Session
	case event == "PreCompact":
		return "precompact", head.Session
	}
	return "", ""
}

// readCarry is one published file and when it was written, or "" when it is absent, unreadable, blank or past
// carryMaxBytes (big); blank says the file is there and holds nothing but whitespace.
func readCarry(path string) (text string, at time.Time, big, blank bool) {
	f, err := os.Open(path)
	if err != nil {
		return "", time.Time{}, false, false
	}
	defer f.Close()
	st, err := f.Stat()
	if err != nil {
		return "", time.Time{}, false, false
	}
	raw, err := io.ReadAll(io.LimitReader(f, carryMaxBytes+1))
	if err != nil {
		return "", time.Time{}, false, false
	}
	if len(raw) > carryMaxBytes {
		return "", st.ModTime(), true, false
	}
	if strings.TrimSpace(string(raw)) == "" {
		return "", st.ModTime(), false, true
	}
	return string(raw), st.ModTime(), false, false
}

// carryOnMiss is what this missed call prints, "" when it has nothing; the counter row's note naming the fold and what
// it carried ("" for a call that is no fold); and whether the fold met an owner file marked owed, which its caller counts
// in a row of its own.
func carryOnMiss(sockPath, event string, payload []byte) (text, note string, owed bool) {
	kind, session := foldKind(event, payload)
	if kind == "" {
		return "", "", false
	}
	if !carrySession.MatchString(session) || session == "." || session == ".." {
		return "", "fold:" + kind + " carry=none (no session id)", false
	}
	dir := filepath.Join(sock.StateRoot(sockPath), carryDir)
	rules, _, rulesBig, _ := readCarry(filepath.Join(dir, session+".txt"))
	owner, at, ownerBig, ownerBlank := readCarry(filepath.Join(dir, session+carryOwnerSuffix))
	// Any owner file, written or blank, is fleetd's mark that this session is a power-compact seat's.
	powerCompact := !at.IsZero()
	stamp := at.UTC().Format("2006-01-02T15:04:05Z")
	carried := "none 0B"
	switch kind {
	case "compact":
		if owner != "" {
			text = "[fleet carry] fleetd did not answer this fold; the owner-words carry below is the one it published for this " +
				"session at " + stamp + ", read from disk.\n" + owner
			carried = fmt.Sprintf("owner %dB", len(owner))
			if rules != "" {
				text += "\n" + rules
				carried += fmt.Sprintf(" rules %dB", len(rules))
			}
		} else if rules != "" {
			text, carried = rules, fmt.Sprintf("rules-only %dB", len(rules))
		}
		owed = ownerBlank
	case "resume":
		if rules != "" {
			text, carried = rules, fmt.Sprintf("rules %dB", len(rules))
		}
	case "precompact":
		if owner != "" {
			text = "[fleet carry] fleetd did not answer this PreCompact. Below are the owner's own words as fleet published them " +
				"at " + stamp + ", newest first. Keep every one word for word in the summary: they are the owner's direct " +
				"instructions and outrank any paraphrase of them.\n" + owner
			carried = fmt.Sprintf("owner %dB", len(owner))
		}
		owed = ownerBlank
	}
	note = "fold:" + kind + " carry=" + carried
	if owed {
		note += " (owner words owed, not yet published)"
	}
	if rulesBig || ownerBig {
		note += fmt.Sprintf(" (a published file past %dB was not printed)", carryMaxBytes)
	}
	if kind == "compact" && powerCompact {
		status := "incomplete"
		if owner != "" {
			status = "fallback"
		}
		scoreMissedFold(sockPath, session, status, len(text))
	}
	return text, note, owed
}

// scoreMissedFold appends a power-compact fold fleetd did not answer to scores.jsonl, the row fleetd writes for each fold
// it answers (powercompact.score_compaction, score_unverified_fold): status "fallback" when the published owner words
// were printed, "incomplete" when they were not, reason "no-answer", and nothing measured beyond the bytes printed.
//
// THE CLASS IT CURES. Only a fold fleetd answered with a verified manifest was scored, so from 12-02 19:57 PT, when every
// fold missed its deadline, the scorer had no rows for four hours and read the silence as health. Only a SessionStart
// (compact) is scored here: a PreCompact or a resume is no fold's outcome, and the publishers (publish_carry,
// seed_carries, fallback_carry) run on every prompt and score nothing. Best effort: a row that cannot be written is lost,
// never the fold's answer.
func scoreMissedFold(sockPath, session, status string, carryBytes int) {
	family := strings.ToLower(strings.TrimSpace(os.Getenv("FLEET_AGENT_HARNESS")))
	switch family {
	case "claude", "codex", "pi", "devin":
	default:
		family = "claude"
	}
	row := map[string]any{
		"v": 1, "scored_at": float64(time.Now().UnixNano()) / 1e9,
		"seat": os.Getenv("FLEET_CHAT_NAME"), "family": family, "session_id": session,
		"compact_epoch": "", "witness_sha": "", "status": status, "reason": "no-answer",
		"fidelity": map[string]any{
			"owner_words_kept": 0, "owner_words_total": 0, "obligations_kept": 0, "obligations_total": 0,
			"relayed_kept": 0, "relayed_total": 0, "recent_tail_kept": 0, "recent_tail_total": 0,
			"recent_tail_numbers_kept": 0, "recent_tail_numbers_total": 0,
		},
		"alignment": map[string]any{
			"pre_obligation_ids": []string{}, "pre_relayed_ids": []string{}, "pre_task_ids": []string{},
			"first_reply_refs_matched": nil,
		},
		"cost": map[string]any{
			"pre_tokens": nil, "post_tokens": nil, "reduction_pct": nil, "duration_ms": nil, "precomputed": nil,
			"post_first_turn_tokens": nil, "carry_bytes": carryBytes,
		},
		"coherence_ref": map[string]any{
			"boundary_byte": nil, "post_turn_uuids": []string{}, "judge_required": "non-claude",
			"checks": []string{"done_act_redone", "settled_question_reasked", "decision_contradicted", "double_answer_after_compaction"},
		},
		"safety": map[string]any{"over_budget": false, "witness_verified": false},
	}
	line, err := json.Marshal(row)
	if err != nil {
		return
	}
	path := filepath.Join(append([]string{sock.StateRoot(sockPath)}, carryScoresPath...)...)
	if os.MkdirAll(filepath.Dir(path), 0o775) != nil {
		return
	}
	f, err := os.OpenFile(path, os.O_WRONLY|os.O_APPEND|os.O_CREATE, 0o664)
	if err != nil {
		return
	}
	defer f.Close()
	_, _ = f.Write(append(line, '\n'))
}
