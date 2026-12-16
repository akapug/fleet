// Package commandhelp owns command-placement corrections and nearest-spelling
// lookup, not routing or execution. The embedded placement data generates
// command-tree.md's Gone section; typo candidates come from the caller's catalog.
// Availability comes from the release's real routes and aliases, never a switch.
package commandhelp

import (
	_ "embed"
	"encoding/json"
	"fmt"
	"strings"
	"unicode/utf8"
)

//go:embed corrections.json
var source []byte

type Entry struct {
	Prompt string  `json:"prompt"`
	Group  int     `json:"group,omitempty"`
	Action string  `json:"action"`
	Target *string `json:"target"`
	Reason string  `json:"reason"`
}

var entries = func() []Entry {
	var doc struct {
		Schema  int     `json:"schema"`
		Entries []Entry `json:"entries"`
	}
	if err := json.Unmarshal(source, &doc); err != nil || doc.Schema != 1 {
		panic("invalid embedded command correction table")
	}
	seen := map[string]bool{}
	for _, e := range doc.Entries {
		if e.Prompt == "" || seen[e.Prompt] || strings.ContainsAny(e.Prompt+e.Reason, "\r\n") ||
			(e.Action != "refuse" && e.Action != "legacy") ||
			(e.Target != nil && (*e.Target == "" || strings.ContainsAny(*e.Target, "\r\n"))) {
			panic("invalid embedded command correction entry")
		}
		seen[e.Prompt] = true
	}
	return doc.Entries
}()

func leading(words, prefix []string) bool {
	if len(words) < len(prefix) {
		return false
	}
	for i, word := range prefix {
		if words[i] != word {
			return false
		}
	}
	return true
}

// Find uses whole leading argv tokens. It never scans a body behind --, quotes,
// a settings key's substring, or words embedded in another command's arguments.
func Find(product string, args []string) *Entry {
	words := append([]string{product}, args...)
	var best *Entry
	for i := range entries {
		e := &entries[i]
		if leading(words, strings.Fields(e.Prompt)) && (best == nil || len(e.Prompt) > len(best.Prompt)) {
			best = e
		}
	}
	return best
}

// Nearest returns one plausible spelling from the caller's served catalog, never
// an instruction to execute it. An exact match needs no correction. A whole-token
// suffix identifies a misplaced command only when exactly one candidate owns it;
// ambiguous placements return nothing. Otherwise at most two rune edits (one for
// short words) count; adjacent transpositions count as one. Equal edit distances
// use lexical order, independent of catalog/map iteration order.
func Nearest(input string, candidates []string) string {
	if input == "" {
		return ""
	}
	placement, ambiguous := "", false
	for _, candidate := range candidates {
		if candidate == input {
			return ""
		}
		if strings.HasSuffix(candidate, " "+input) {
			if placement != "" && placement != candidate {
				ambiguous = true
			}
			placement = candidate
		}
	}
	if ambiguous {
		return ""
	}
	if placement != "" {
		return placement
	}
	limit := 2
	size := utf8.RuneCountInString(input)
	if size <= 3 {
		limit = 1
	}
	best, distance := "", limit+1
	for _, candidate := range candidates {
		length := utf8.RuneCountInString(candidate)
		if candidate == "" || length < size-limit || length > size+limit {
			continue
		}
		a, b := []rune(input), []rune(candidate)
		previous, before, row := make([]int, len(b)+1), make([]int, len(b)+1), make([]int, len(b)+1)
		for j := range previous {
			previous[j] = j
		}
		for i, left := range a {
			row[0] = i + 1
			for j, right := range b {
				cost := 1
				if left == right {
					cost = 0
				}
				row[j+1] = min(previous[j+1]+1, row[j]+1, previous[j]+cost)
				if i > 0 && j > 0 && left == b[j-1] && a[i-1] == right {
					row[j+1] = min(row[j+1], before[j-1]+1)
				}
			}
			before, previous, row = previous, row, before
		}
		d := previous[len(b)]
		if d <= limit && (d < distance || d == distance && candidate < best) {
			best, distance = candidate, d
		}
	}
	return best
}

// Routed checks declared availability only, not backend health. The release
// door separately proves handlers/entrypoints. There is no execution/probe here.
// Alias resolution is one hop, matching the native front. A bare product alias
// does not establish every hypothetical subcommand beneath it.
func Routed(target string, routes map[string]string, aliases map[string][]string) bool {
	words := strings.Fields(target)
	if len(words) == 0 {
		return false
	}
	alias, width := "", 0
	for name := range aliases {
		prefix := strings.Fields(name)
		if len(prefix) > width && leading(words, prefix) {
			alias, width = name, len(prefix)
		}
	}
	if alias != "" {
		if width == 1 && len(words) > 1 {
			return false
		}
		words = append(append([]string{}, aliases[alias]...), words[width:]...)
	}
	for name, route := range routes {
		prefix := strings.Fields(name)
		if len(prefix) == 0 || (len(prefix) == 1 && len(words) > 1) {
			continue
		}
		if (route == "new" || route == "old") && leading(words, prefix) {
			return true
		}
	}
	return false
}

// Hint is the one teaching line. A legacy spelling has no handler of its own in 0.1, so the front answers it not-yet after
// this line, and the line claims no more than where the live spelling is.
func Hint(e *Entry) string {
	if e.Action == "legacy" {
		return fmt.Sprintf("%s: use %s; this is the old spelling.", e.Prompt, *e.Target)
	}
	return fmt.Sprintf("%s: use %s; wrong placement; original command behavior unchanged.", e.Prompt, *e.Target)
}
