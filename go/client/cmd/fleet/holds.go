package main


import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"unicode"

	"github.com/akapug/fleet/client/internal/sock"
)

const (
	holdsFile   = "hook-holds.json"
	holdsFormat = "fleet-hook-holds/1"
)

type holdClause struct {
	field    string
	in       []string
	hasIn    bool
	runs     [][]string
	nonblank bool
}

type hold struct {
	Name   string
	Event  string
	Stderr string
	when   []holdClause
}

// readClause decodes one clause, refusing a key or a shape this client doesn't know: a newer fleetd's clause must never
// read as a looser one.
func readClause(raw json.RawMessage) (holdClause, error) {
	var members map[string]json.RawMessage
	if err := json.Unmarshal(raw, &members); err != nil {
		return holdClause{}, err
	}
	var c holdClause
	if err := json.Unmarshal(members["field"], &c.field); err != nil || c.field == "" {
		return holdClause{}, fmt.Errorf("a clause names no field")
	}
	tests := 0
	for key, value := range members {
		switch key {
		case "field":
		case "in":
			if err := json.Unmarshal(value, &c.in); err != nil {
				return holdClause{}, fmt.Errorf("clause %s: in: %v", c.field, err)
			}
			c.hasIn = true
			tests++
		case "runs":
			if err := json.Unmarshal(value, &c.runs); err != nil || len(c.runs) == 0 {
				return holdClause{}, fmt.Errorf("clause %s: runs is not a list of commands", c.field)
			}
			for _, words := range c.runs {
				if len(words) == 0 {
					return holdClause{}, fmt.Errorf("clause %s: runs names an empty command", c.field)
				}
			}
			tests++
		case "nonblank":
			if err := json.Unmarshal(value, &c.nonblank); err != nil || !c.nonblank {
				return holdClause{}, fmt.Errorf("clause %s: nonblank is not true", c.field)
			}
			tests++
		default:
			return holdClause{}, fmt.Errorf("clause %s: unknown test %q", c.field, key)
		}
	}
	if tests != 1 {
		return holdClause{}, fmt.Errorf("clause %s carries %d tests, not 1", c.field, tests)
	}
	return c, nil
}

func readHold(raw json.RawMessage) (hold, error) {
	var h struct {
		Name   string            `json:"name"`
		Event  string            `json:"event"`
		Stderr string            `json:"stderr"`
		When   []json.RawMessage `json:"when"`
	}
	if err := json.Unmarshal(raw, &h); err != nil {
		return hold{}, err
	}
	if h.Name == "" || h.Event == "" || h.Stderr == "" || len(h.When) == 0 {
		return hold{}, fmt.Errorf("a hold lacks its name, event, stderr or clauses")
	}
	out := hold{Name: h.Name, Event: h.Event, Stderr: h.Stderr}
	for _, raw := range h.When {
		c, err := readClause(raw)
		if err != nil {
			return hold{}, fmt.Errorf("hold %s: %v", h.Name, err)
		}
		out.when = append(out.when, c)
	}
	return out, nil
}

// pythonSpace is Python str.strip's whitespace predicate (holds.py matches and actors.py sidechain_agent).
// Python includes the C0 information separators in addition to Unicode White_Space, unlike Go's TrimSpace.
func pythonSpace(r rune) bool {
	return unicode.IsSpace(r) || r >= '\u001c' && r <= '\u001f'
}

// holdMatches is holds.py's `matches`: every clause holds on the payload.
func holdMatches(h hold, event string, payload map[string]any) bool {
	if h.Event != event {
		return false
	}
	for _, c := range h.when {
		var value any = payload
		for _, part := range strings.Split(c.field, ".") {
			object, ok := value.(map[string]any)
			if !ok {
				value = nil
				break
			}
			value = object[part]
		}
		text, ok := value.(string)
		if !ok {
			return false
		}
		if c.hasIn {
			found := false
			for _, want := range c.in {
				if text == want {
					found = true
					break
				}
			}
			if !found {
				return false
			}
		} else if c.runs != nil {
			if !runsAny(text, c.runs, runsDepth) {
				return false
			}
		} else if strings.TrimFunc(text, pythonSpace) == "" {
			return false
		}
	}
	return true
}

func corruptHoldBlocks(event string, payload []byte) bool {
	event, payload = asFleetCall(event, payload)
	if event != "PreToolUse" {
		return false
	}
	var call map[string]any
	if json.Unmarshal(payload, &call) != nil {
		return false
	}
	agentID, ok := call["agent_id"].(string)
	return ok && strings.TrimFunc(agentID, pythonSpace) != ""
}

// heldOnMiss is the hold this missed call matches, or nil, read as the fleet call it is (cursor.go's asFleetCall); note is what to say when the published holds could not
// all be read (no file, a bad document, a hold this client can't read), "" when they were. corrupt is true when the
// holds file exists (or cannot be read for a reason other than ENOENT) and cannot be safely parsed/evaluated.
func heldOnMiss(sockPath, event string, payload []byte) (*hold, string, bool) {
	where := filepath.Join(sock.StateRoot(sockPath), holdsFile)
	blocks := corruptHoldBlocks(event, payload)
	event, payload = asFleetCall(event, payload)
	// missSays is the sentence a miss ends on: an absent file leaves the call unchecked; a corrupt file blocks nested PreToolUse.
	missSays := func(corrupt bool) string {
		if corrupt && blocks {
			return "the call is blocked"
		}
		return "the call runs unchecked"
	}
	raw, err := os.ReadFile(where)
	if err != nil {
		corrupt := !errors.Is(err, os.ErrNotExist)
		return nil, fmt.Sprintf("NO always-hold denials applied: %v; %s", err, missSays(corrupt)), corrupt
	}
	var doc struct {
		Format string            `json:"format"`
		Holds  []json.RawMessage `json:"holds"`
		// More are the holds with a test a client before this one does not know. In "holds" one such clause makes that
		// client block every subagent's call, so fleetd writes them where it does not look.
		More []json.RawMessage `json:"more_holds"`
	}
	if err := json.Unmarshal(raw, &doc); err != nil || doc.Format != holdsFormat {
		why := fmt.Sprintf("format %q, not %q", doc.Format, holdsFormat)
		if err != nil {
			why = err.Error()
		}
		return nil, fmt.Sprintf("NO always-hold denials applied: %s won't read (%s); %s", where, why, missSays(true)), true
	}
	var call map[string]any
	if json.Unmarshal(payload, &call) != nil {
		call = map[string]any{}
	}
	var unread []string
	for _, raw := range doc.Holds {
		h, err := readHold(raw)
		if err != nil {
			unread = append(unread, err.Error())
			continue
		}
		if holdMatches(h, event, call) {
			return &h, "", false
		}
	}
	// A hold under "more_holds" this client can't read is said and blocks nothing.
	var newer []string
	for _, raw := range doc.More {
		h, err := readHold(raw)
		if err != nil {
			newer = append(newer, err.Error())
		} else if holdMatches(h, event, call) {
			return &h, "", false
		}
	}
	if len(unread) > 0 {
		return nil, fmt.Sprintf("%d always-hold denial(s) in %s won't read and were not applied: %s; %s", len(unread), where,
			strings.Join(unread, "; "), missSays(true)), true
	}
	if len(newer) > 0 {
		return nil, fmt.Sprintf("%d newer always-hold denial(s) in %s won't read and were not applied: %s; %s", len(newer), where,
			strings.Join(newer, "; "), missSays(false)), false
	}
	return nil, "", false
}
