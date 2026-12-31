package main

//	<state root>/hook-carry/<session>.txt        the pinned-rules restore and the recovery pointer
//	<state root>/hook-carry/<session>.owner.txt  the owner-words carry: the inline block powercompact delivers, naming the
//	                                             overflow file that holds every owner word in full
//
// A miss prints them: SessionStart(compact) both, SessionStart(resume) the rules (its transcript still holds the
// words), and PreCompact the owner words as compaction instructions, which Claude Code hands the summarizer from a
// hook's exit-0 stdout (its newCustomInstructions, cut at 10,000 characters). A read, never a wait. Each miss's
// counter row names what the fold carried: "carry=owner NB" with the owner words' bytes, "carry=rules-only" for a
// compaction that got the rules and none of the owner's words, "carry=none". An owner file that is there and blank
// is fleetd's mark that the words are OWED and not yet published (a power-compact session whose transcript it has
// not finished reading): a fold that meets one carried less than the seat is promised, and is counted in a row of
// its own (carryOwedWhy), so the readings tell that hole from a plain seat's rules-only fold.

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/ownkey"
	"github.com/akapug/fleet/client/internal/sock"
)

const (
	carryDir         = "hook-carry"
	carryOwnerSuffix = ".owner.txt"
)

// carryOwedWhy is the counter row's reason for a fold that met an owner file marked owed.
const carryOwedWhy = "fold_owner_words_owed"

var carryScoresPath = []string{".state", "powercompact", "scores.jsonl"}

var carryFoldsPath = []string{".state", "powercompact", "folds"}

const foldScanBytes = 16 << 20

const foldOwnSlack = 2 * time.Second

var foldAskedAt = time.Now()

const foldFirst = "start"

// carryMaxBytes bounds each file a miss prints: fleetd bounds the pair by powercompact's inline cap, far below this. A file
// past it is not printed, and the counter row says so.
const carryMaxBytes = 16 << 10

// carrySession is compaction.py's _FALLBACK_SID: a session id that is one plain file name.
var carrySession = regexp.MustCompile(`^[A-Za-z0-9._-]{1,128}$`)

// foldKind is the fold a missed call belongs to: "compact" or "resume" for a SessionStart, "precompact" for a PreCompact,
// "" for any other call. A subagent's own compaction (non-empty agent_id) shares the parent's session_id; it must not
// read the parent seat's carry or score the parent session.
func foldKind(event string, payload []byte) (kind, session, agent string) {
	if event != "SessionStart" && event != "PreCompact" {
		return "", "", "" // the common miss: no payload parse
	}
	var head struct {
		Source  string `json:"source"`
		Session string `json:"session_id"`
		Agent   string `json:"agent_id"`
	}
	_ = json.Unmarshal(payload, &head)
	head.Agent = strings.TrimSpace(head.Agent)
	switch {
	case event == "SessionStart" && (head.Source == "compact" || head.Source == "resume"):
		return head.Source, head.Session, head.Agent
	case event == "PreCompact":
		return "precompact", head.Session, head.Agent
	}
	return "", "", ""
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
	kind, session, agent := foldKind(event, payload)
	if kind == "" {
		return "", "", false
	}
	if agent != "" {
		// Subagents share their parent's session_id; never print the parent seat's carry into a helper or score
		// the parent session in scores.jsonl. fleetd holds undelivered helper SessionStart notes in
		// <session>.<agent>.held.txt for the helper's next PostToolUse.
		return "", "fold:" + kind + " carry=helper-skip", false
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
		var head struct {
			Transcript string `json:"transcript_path"`
		}
		_ = json.Unmarshal(payload, &head)
		scoreMissedFold(sockPath, session, foldID(head.Transcript), status, len(text))
	}
	return text, note, owed
}

func foldID(transcript string) string {
	if !filepath.IsAbs(transcript) || !strings.HasSuffix(transcript, ".jsonl") {
		return ""
	}
	f, err := os.Open(transcript)
	if err != nil {
		return ""
	}
	defer f.Close()
	st, err := f.Stat()
	if err != nil || !st.Mode().IsRegular() {
		return ""
	}
	off := st.Size() - foldScanBytes
	if off < 0 {
		off = 0
	}
	buf := make([]byte, st.Size()-off)
	if _, err := io.ReadFull(io.NewSectionReader(f, off, int64(len(buf))), buf); err != nil {
		return ""
	}
	if off > 0 {
		// The tail starts inside a record: it is no line of its own.
		i := bytes.IndexByte(buf, '\n')
		if i < 0 {
			return ""
		}
		buf = buf[i+1:]
	}
	lines := bytes.Split(buf, []byte{'\n'})
	for i := len(lines) - 1; i >= 0; i-- {
		if !bytes.Contains(lines[i], []byte(`"compact_boundary"`)) {
			continue
		}
		var rec struct {
			Type      string `json:"type"`
			Subtype   string `json:"subtype"`
			Sidechain bool   `json:"isSidechain"`
			UUID      string `json:"uuid"`
			Stamp     string `json:"timestamp"`
		}
		if json.Unmarshal(lines[i], &rec) != nil || rec.Type != "system" || rec.Subtype != "compact_boundary" || rec.Sidechain {
			continue
		}
		if at, err := time.Parse(time.RFC3339Nano, rec.Stamp); err == nil && at.After(foldAskedAt.Add(-foldOwnSlack)) {
			continue // the fold's own boundary, written ahead of its hook
		}
		if carrySession.MatchString(rec.UUID) && rec.UUID != "." && rec.UUID != ".." {
			return rec.UUID
		}
		return ""
	}
	if off == 0 {
		return foldFirst
	}
	return ""
}

// claimFold creates the fold's terminal record holding line, never over another: false when a writer already scored this
// fold (its row is the one the fold keeps). A store that cannot take the record (no directory, no hard links) does not
// stop the row, which is then written unclaimed as before.
func claimFold(root, session, fold string, line []byte) bool {
	dir := filepath.Join(append([]string{root}, carryFoldsPath...)...)
	if os.MkdirAll(dir, 0o775) != nil {
		return true
	}
	tmp, err := os.CreateTemp(dir, ".claim-*")
	if err != nil {
		return true
	}
	_, werr := tmp.Write(append(line, '\n'))
	cerr := tmp.Close()
	defer os.Remove(tmp.Name())
	if werr != nil || cerr != nil {
		return true
	}
	err = os.Link(tmp.Name(), filepath.Join(dir, session+".after-"+fold+".json"))
	return !errors.Is(err, os.ErrExist)
}

// scoreMissedFold appends a power-compact fold fleetd did not answer to scores.jsonl, the row fleetd writes for each fold
// it answers (powercompact.score_compaction, score_unverified_fold): status "fallback" when the published owner words
// were printed, "incomplete" when they were not, reason "no-answer", and nothing measured beyond the bytes printed.
func scoreMissedFold(sockPath, session, fold, status string, carryBytes int) {
	family := strings.ToLower(strings.TrimSpace(os.Getenv("FLEET_AGENT_HARNESS")))
	switch family {
	case "claude", "codex", "pi", "devin":
	default:
		family = "claude"
	}
	root := sock.StateRoot(sockPath)
	rawSeat := os.Getenv("FLEET_CHAT_NAME")
	seat := ownkey.CurrentName(ownkey.GlobalFromState(root), rawSeat)
	if seat == rawSeat {
		if global, err := envhome.GlobalDir(); err == nil {
			seat = ownkey.CurrentName(global, rawSeat)
		}
	}
	row := map[string]any{
		"v": 1, "scored_at": float64(time.Now().UnixNano()) / 1e9,
		"seat": seat, "family": family, "session_id": session,
		"compact_epoch": "", "witness_sha": "", "fold_id": "", "after_fold": fold, "status": status, "reason": "no-answer",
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
	if fold != "" && !claimFold(root, session, fold, line) {
		return
	}
	path := filepath.Join(append([]string{root}, carryScoresPath...)...)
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
