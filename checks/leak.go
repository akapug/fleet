package main

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"sort"
	"strings"
)

// leakPrefilters compiles whole-file multiline prefilters so patterns absent from a file skip per-line regex calls.
// Any pattern with \A or \z stays unfiltered (nil prefilter) so zero false negatives are possible.
func leakPrefilters(patterns []Pattern) []*regexp.Regexp {
	prefilters := make([]*regexp.Regexp, len(patterns))
	for i, p := range patterns {
		if !strings.Contains(p.Regex, `\A`) && !strings.Contains(p.Regex, `\z`) {
			if re, err := regexp.Compile("(?m)" + p.Regex); err == nil {
				prefilters[i] = re
			}
		}
	}
	return prefilters
}

// scanLeakContent scans one file's path and line contents with the shared pattern/private-name rules.
func scanLeakContent(f, shown, pathWhere string, b []byte, l LeakSettings, prefilters []*regexp.Regexp, names []string, nameParts [][]string) []leakHit {
	if words, picture := pictureWords(b); picture {
		b = words
	}
	hits := leakHitsCore(f, pathWhere, nil, f, l, l.Patterns, names, nameParts)
	var active []Pattern
	for i, p := range l.Patterns {
		if i >= len(prefilters) || prefilters[i] == nil || prefilters[i].Match(b) {
			active = append(active, p)
		}
	}
	if len(active) == 0 && len(names) == 0 {
		return hits
	}
	rem := string(b)
	for lineNo := 1; ; lineNo++ {
		line, rest, hasNL := strings.Cut(rem, "\n")
		where := ""
		loc := func() string {
			if where == "" {
				where = fmt.Sprintf("%s:%d", shown, lineNo)
			}
			return where
		}
		if lh := leakHitsCore(f, "", loc, line, l, active, names, nameParts); len(lh) > 0 {
			hits = append(hits, lh...)
		}
		if !hasNL {
			break
		}
		rem = rest
	}
	return hits
}

// newLines is b with every line old also holds emptied, so what is left keeps its line number.
func newLines(old, b []byte) []byte {
	if len(old) == 0 {
		return b
	}
	held := map[string]bool{}
	for _, line := range strings.Split(string(old), "\n") {
		held[line] = true
	}
	lines := strings.Split(string(b), "\n")
	for i, line := range lines {
		if held[line] {
			lines[i] = ""
		}
	}
	return []byte(strings.Join(lines, "\n"))
}

// leakAdvice is the edit-preview advice for one leak finding; it never echoes the matched token or source line.
func leakAdvice(code, allowFile string) string {
	switch code {
	case "HOST_PATH":
		return "a host path; use a synthetic path (e.g. /home/op), or admit it in " + allowFile + " with why"
	case "EMAIL":
		return "an email address; use a synthetic address (e.g. dev@example.invalid), or admit it in " + allowFile + " with why"
	case "SECRET":
		return "a credential shape; remove it or use a synthetic placeholder, or admit it in " + allowFile + " with why"
	case "TAILNET":
		return "a tailnet address; use a synthetic address (100.64.0.0) or an RFC 5737 test IP, or admit it in " + allowFile + " with why"
	case "HOSTNAME":
		return "a private-use hostname; use a synthetic host name, or admit it in " + allowFile + " with why"
	default:
		return "matches a leak pattern; write the synthetic form, or admit it in " + allowFile + " with why"
	}
}

// LeakAllow is one row of leak.allow_file: a finding it admits, and why.
type LeakAllow struct {
	Code  string `json:"code"`
	Path  string `json:"path"`
	Token string `json:"token,omitempty"`
	ID    string `json:"id,omitempty"`
	Why   string `json:"why"`
}

type leakHit struct {
	Finding
	path, token string
}

func splitNameParts(names []string) [][]string {
	if len(names) == 0 {
		return nil
	}
	parts := make([][]string, len(names))
	for i, name := range names {
		parts[i] = word.FindAllString(name, -1)
	}
	return parts
}

func leakHitsCore(path, where string, locFn func() string, line string, l LeakSettings, patterns []Pattern, names []string, nameParts [][]string) []leakHit {
	var out []leakHit
	loc := func() string {
		if locFn != nil {
			return locFn()
		}
		return where
	}
	for _, p := range patterns {
		for _, m := range p.re.FindAllStringSubmatchIndex(line, -1) {
			start, end := m[0], m[1]
			if len(m) > 2 {
				start, end = m[2], m[3]
			}
			if start < 0 {
				continue
			}
			tok := line[start:end]
			if synthetic(tok, l.Synthetic[p.Class]) {
				continue
			}
			// A SYSTEMD TEMPLATE UNIT NAME is not an address and not a leak: a name of the form name@"instance"suffix
			// reads as a local part, an at-sign and a dotted domain, and a fixture that names a unit would be refused as a
			// leaked address. The suffix decides it, never the at-sign. Written as a code test rather than a regex
			// lookahead because Go's RE2 has none. (This comment spells the shape with pieces so it does not trip the
			// very scan it describes.)
			if systemdUnit(tok) {
				continue
			}
			// The n of a written newline right before a Python decorator is no name of an address.
			if p.Class == "EMAIL" && strings.HasPrefix(tok, "n@") && strings.HasSuffix(line[:start], `\`) {
				continue
			}
			say := fmt.Sprintf("%s (%s, id %s)", tok, p.Name, leakID(tok, l))
			if contains(l.Quiet, p.Class) {
				say = fmt.Sprintf("%s, id %s", p.Name, leakID(tok, l))
			}
			out = append(out, leakHit{Finding{p.Class, loc(), say + ": write the synthetic form, or admit it in " + l.AllowFile + " with why"}, path, tok})
		}
	}
	for _, sp := range nameSpansWith(line, names, nameParts) {
		tok := names[sp.entry-1]
		out = append(out, leakHit{Finding{"PRIVATE_NAME", loc(), fmt.Sprintf("names private-name entry %d (id %s): write a generic word (the hub, a build node, a seat), or admit the id in %s with why", sp.entry, leakID(tok, l), l.AllowFile)}, path, tok})
	}
	return out
}

// synthetic reports whether a token is a fixture's invention: an exact entry, an entry "*x" the token ends with, or "x*" it begins with.
// systemdUnit reports whether tok is a systemd template unit name: `<name>@<instance><suffix>` where the suffix is one
// of the unit types systemd defines. The EMAIL pattern matches such a name because `.service` (or `.socket`, and the
// rest) reads as a TLD; this says what the suffix means, which a regex without lookahead cannot.
func systemdUnit(tok string) bool {
	at := strings.LastIndex(tok, "@")
	if at <= 0 || at == len(tok)-1 {
		return false
	}
	inst := tok[at+1:]
	dot := strings.LastIndex(inst, ".")
	if dot <= 0 || dot == len(inst)-1 {
		return false
	}
	suffix := inst[dot+1:]
	if suffix == "d" {
		// A drop-in DIRECTORY is `<unit>.d` (morph-proxy@seat.service.d), so the suffix seen here is "d" and the unit
		// type is the component before it. systemd defines no unit type "d", so this is unambiguous.
		if prev := strings.LastIndex(inst[:dot], "."); prev > 0 {
			suffix = inst[prev+1 : dot]
		}
	}
	switch suffix {
	case "service", "socket", "timer", "target", "mount", "automount", "path", "slice", "scope", "device", "swap":
		return true
	}
	return false
}

func synthetic(tok string, list []string) bool {
	low := strings.ToLower(tok)
	for _, s := range list {
		s = strings.ToLower(s)
		if low == s || (strings.HasPrefix(s, "*") && strings.HasSuffix(low, s[1:])) || (strings.HasSuffix(s, "*") && strings.HasPrefix(low, s[:len(s)-1])) {
			return true
		}
	}
	return false
}

var folderCodes = map[string]bool{"HOSTNAME": true, "EMAIL": true, "HOST_PATH": true, "TAILNET": true, "PRIVATE_NAME": true}

// admitted is the index of the allow row that admits a hit, or -1.
func admitted(allow []LeakAllow, h leakHit) int {
	for k, a := range allow {
		folder := folderCodes[a.Code] && strings.HasSuffix(a.Path, "/")
		if a.Code != h.Code || !(h.path == a.Path || (folder && strings.HasPrefix(h.path, a.Path))) {
			continue
		}
		if (a.Token != "" && strings.EqualFold(a.Token, h.token)) || (a.ID != "" && strings.EqualFold(a.ID, leakIDRaw(h.token, len(a.ID)))) {
			return k
		}
	}
	return -1
}

func leakID(tok string, l LeakSettings) string { return leakIDRaw(tok, l.IDLen) }

// leakIDRaw is the first n hex digits of the sha256 of the lower-cased token: the id an allow row carries in place of a
// name it must not write.
func leakIDRaw(tok string, n int) string {
	sum := sha256.Sum256([]byte(strings.ToLower(tok)))
	h := hex.EncodeToString(sum[:])
	if n <= 0 || n > len(h) {
		return h
	}
	return h[:n]
}

func contains(list []string, s string) bool {
	for _, x := range list {
		if x == s {
			return true
		}
	}
	return false
}

// readLeakAllow reads the allow file; a tree without one admits nothing. A top-level "_doc" note string is allowed while
// every other unknown field stays refused. A row with no why, no path, or not exactly one of token and id is an error,
// never a silent admission; a PRIVATE_NAME row carries an id, never the name.
func readLeakAllow(tip Tree, l LeakSettings) ([]LeakAllow, error) {
	b, ok, err := readOptional(tip, l.AllowFile)
	if err != nil || !ok {
		return nil, err
	}
	var doc struct {
		Doc  string      `json:"_doc,omitempty"`
		Rows []LeakAllow `json:"rows"`
	}
	if err := strictJSON(b, &doc); err != nil {
		return nil, fmt.Errorf("%s: %w", l.AllowFile, err)
	}
	for k, a := range doc.Rows {
		bad := ""
		switch {
		case a.Code == "" || a.Path == "" || strings.TrimSpace(a.Why) == "":
			bad = "needs code, path and why"
		case (a.Token == "") == (a.ID == ""):
			bad = "needs exactly one of token and id"
		case a.Code == "PRIVATE_NAME" && a.Token != "":
			bad = "admits a private name by its id, never the name"
		case a.ID != "":
			minLen := l.IDLen
			if minLen < 8 {
				minLen = 8
			}
			if len(a.ID) < minLen || len(a.ID) > 64 || !isHex(a.ID) {
				bad = fmt.Sprintf("id %q must be %d..64 hex characters", a.ID, minLen)
			}
		}
		if bad != "" {
			return nil, fmt.Errorf("%s row %d %s", l.AllowFile, k+1, bad)
		}
	}
	return doc.Rows, nil
}

func readPrivateNames(l LeakSettings, p string) ([]string, string) {
	if p == "" {
		return nil, fmt.Sprintf("private names not read: $%s is unset, so only the in-repo patterns ran", l.NamesFileEnv)
	}
	b, err := os.ReadFile(p)
	if err != nil {
		if errors.Is(err, fs.ErrNotExist) {
			return nil, fmt.Sprintf("PRIVATE_NAMES_UNKNOWN: $%s names a file that does not exist", l.NamesFileEnv)
		}
		return nil, fmt.Sprintf("PRIVATE_NAMES_UNKNOWN: $%s does not read (%v)", l.NamesFileEnv, err)
	}
	var table map[string]any
	if err := json.Unmarshal(b, &table); err != nil {
		return nil, fmt.Sprintf("PRIVATE_NAMES_UNKNOWN: $%s is not a JSON object (%v)", l.NamesFileEnv, err)
	}
	var out []string
	seen := map[string]bool{}
	add := func(v any) {
		if s, ok := v.(string); ok {
			s = strings.ToLower(strings.TrimSpace(s))
			if s != "" && !seen[s] {
				seen[s] = true
				out = append(out, s)
			}
		}
	}
	for _, k := range l.NamesKeys {
		switch v := table[k].(type) {
		case []any:
			for _, x := range v {
				add(x)
			}
		default:
			add(v)
		}
	}
	if len(out) == 0 {
		return nil, fmt.Sprintf("PRIVATE_NAMES_UNKNOWN: $%s lists no name under leak.names_keys", l.NamesFileEnv)
	}
	return out, fmt.Sprintf("private names read: %d entries", len(out))
}

// word is the grammar of a name: it is matched as whole words of letters and digits.
var word = regexp.MustCompile(`[A-Za-z0-9]+`)

type nameSpan struct{ start, end, entry int }

func nameSpansWith(line string, names []string, nameParts [][]string) []nameSpan {
	if len(names) == 0 || line == "" {
		return nil
	}
	locs := word.FindAllStringIndex(line, -1)
	words := make([]string, len(locs))
	for i, loc := range locs {
		words[i] = strings.ToLower(line[loc[0]:loc[1]])
	}
	var out []nameSpan
	for i := range locs {
		for n := range names {
			parts := nameParts[n]
			if len(parts) == 0 || i+len(parts) > len(locs) {
				continue
			}
			ok := true
			for j, part := range parts {
				if words[i+j] != part || (j > 0 && (locs[i+j][0] != locs[i+j-1][1]+1 || !strings.ContainsRune("-._", rune(line[locs[i+j-1][1]])))) {
					ok = false
					break
				}
			}
			if ok {
				out = append(out, nameSpan{locs[i][0], locs[i+len(parts)-1][1], n + 1})
			}
		}
	}
	return out
}

func isHex(s string) bool {
	for i := 0; i < len(s); i++ {
		c := s[i]
		if !((c >= '0' && c <= '9') || (c >= 'a' && c <= 'f') || (c >= 'A' && c <= 'F')) {
			return false
		}
	}
	return len(s) > 0
}

func nameMasks(text string, names []string, nameParts [][]string) (spans []maskSpan) {
	for _, sp := range nameSpansWith(text, names, nameParts) {
		spans = append(spans, maskSpan{sp.start, sp.end, fmt.Sprintf("<private-name %d>", sp.entry)})
	}
	return spans
}

// maskSpan is a part of a text that may not be shown, and what stands for it.
type maskSpan struct {
	start, end int
	label      string
}

// maskSpans writes each span's label in its place. Spans that overlap are one, under the label of the first and longest.
func maskSpans(text string, spans []maskSpan) string {
	sort.SliceStable(spans, func(a, b int) bool {
		if spans[a].start != spans[b].start {
			return spans[a].start < spans[b].start
		}
		return spans[a].end > spans[b].end
	})
	var merged []maskSpan
	for _, sp := range spans {
		if n := len(merged); n > 0 && sp.start < merged[n-1].end {
			merged[n-1].end = max(merged[n-1].end, sp.end)
			continue
		}
		merged = append(merged, sp)
	}
	for _, sp := range slices.Backward(merged) {
		text = text[:sp.start] + sp.label + text[sp.end:]
	}
	return text
}

// privatePolicy is what a private name is looked for by: the names, each split into its words, and the rows that admit one.
type privatePolicy struct {
	names []string
	parts [][]string
	allow []LeakAllow
}

func privateDeltaPolicy(base Tree, leak LeakSettings, path string) (privatePolicy, bool) {
	if !filepath.IsAbs(path) {
		return privatePolicy{}, false
	}
	names, _ := readPrivateNames(leak, path)
	if len(names) == 0 {
		return privatePolicy{}, false
	}
	parts := splitNameParts(names)
	for _, words := range parts {
		if len(words) == 0 {
			return privatePolicy{}, false
		}
	}
	allow, err := readLeakAllow(base, leak)
	if err != nil {
		return privatePolicy{}, false
	}
	return privatePolicy{names, parts, allow}, true
}

// privateAdded is how often each private name occurs more in after than in before, for each name that has one. A decrease
// cannot pay for another name, another file, or a hit in the other surface.
func privateAdded(path, before, after string, names []string, parts [][]string, allow []LeakAllow) map[string]int {
	delta := make(map[int]int)
	count := func(text string, step int) {
		for text != "" {
			line, rest, _ := strings.Cut(text, "\n")
			for _, span := range nameSpansWith(line, names, parts) {
				delta[span.entry] += step
			}
			text = rest
		}
	}
	count(before, -1)
	count(after, 1)
	added := map[string]int{}
	for entry, n := range delta {
		if n > 0 && admitted(allow, leakHit{Finding: Finding{Code: "PRIVATE_NAME"}, path: path, token: names[entry-1]}) < 0 {
			added[names[entry-1]] += n
		}
	}
	return added
}

// Only edit previews inherit commitguard's default. Never resolve a missing
// home against the checkout; privateDeltaPolicy requires an absolute path.
func editNamesPath(leak LeakSettings) string {
	if path, _ := namedNamesFile(leak); path != "" {
		return path
	}
	root := fleetHome()
	if root == "" {
		return ""
	}
	return filepath.Join(root, "_global", "local-names.json")
}

// namesFileWord is every fleet program's word for another private names file. A policy may have a word of its own before it
// (leak.names_file_env).
const namesFileWord = "FAB_PRIVATE_NAMES_FILE"

// namedNamesFile is the private names file the environment names, "" where neither word does, and what to say of two files.
func namedNamesFile(leak LeakSettings) (path, said string) {
	own, common := os.Getenv(leak.NamesFileEnv), os.Getenv(namesFileWord)
	switch {
	case strings.TrimSpace(common) == "" || own == common:
		return own, ""
	case own == "":
		return common, ""
	}
	return own, fmt.Sprintf("$%s and $%s name two private names files, and the first one is read", leak.NamesFileEnv, namesFileWord)
}

// fleetHome is this host's fleet home as every reader of it resolves it; "" where HOME is no absolute path.
func fleetHome() string {
	root := "~/.fleet"
	for _, key := range []string{"FLEET_HOME", "FAB_HOME", "MELD_HOME"} {
		if value := os.Getenv(key); strings.TrimSpace(value) != "" {
			root = value
			break
		}
	}
	if root == "~" || strings.HasPrefix(root, "~/") {
		home := os.Getenv("HOME")
		if !filepath.IsAbs(home) {
			return ""
		}
		root = filepath.Join(home, root[1:])
	}
	return root
}
