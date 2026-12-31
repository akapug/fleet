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
	"unicode/utf8"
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
	return scanLeakContentWithState(f, shown, pathWhere, b, b, l, prefilters, names, nameParts)
}

// needsBlockState reports whether scanning body for file f can depend on multiline blockState (HOSTNAME/.local in a
// code extension where a HOSTNAME pattern is active).
func needsBlockState(f string, body []byte, l LeakSettings, prefilters []*regexp.Regexp) bool {
	if !isLocalPropertyExt(strings.ToLower(filepath.Ext(f))) {
		return false
	}
	for i, p := range l.Patterns {
		if p.Class != "HOSTNAME" {
			continue
		}
		if i >= len(prefilters) || prefilters[i] == nil || prefilters[i].Match(body) {
			return true
		}
	}
	return false
}

// scanLeakContentWithState scans scan's non-empty lines (at their 1-based line numbers) while advancing multiline
// blockState from line 1 of full (falling back to scan when full is nil). Prefilters run only against scan so
// untouched lines in full are never flagged and never trigger regex work.
func scanLeakContentWithState(f, shown, pathWhere string, scan, full []byte, l LeakSettings, prefilters []*regexp.Regexp, names []string, nameParts [][]string) []leakHit {
	hits := leakHitsCore(f, pathWhere, nil, f, l, l.Patterns, names, nameParts, blockState{})
	var active []Pattern
	for i, p := range l.Patterns {
		if mayMatch(p.lits, string(scan)) && (i >= len(prefilters) || prefilters[i] == nil || prefilters[i].Match(scan)) {
			active = append(active, p)
		}
	}
	if len(active) == 0 && len(names) == 0 {
		return hits
	}
	ext := strings.ToLower(filepath.Ext(f))
	trackBlocks := isLocalPropertyExt(ext) && slices.ContainsFunc(active, func(p Pattern) bool { return p.Class == "HOSTNAME" })
	var fullRem string
	if trackBlocks {
		if full == nil {
			full = scan
		} else if words, picture := pictureWords(full); picture {
			full = words
		}
		fullRem = string(full)
	}
	scanRem := string(scan)
	fullMore := trackBlocks
	var st blockState
	for lineNo := 1; ; lineNo++ {
		line, rest, hasNL := strings.Cut(scanRem, "\n")
		fullLine := line
		if fullMore {
			fullLine, fullRem, fullMore = strings.Cut(fullRem, "\n")
		}
		if line != "" {
			where := ""
			loc := func() string {
				if where == "" {
					where = fmt.Sprintf("%s:%d", shown, lineNo)
				}
				return where
			}
			if lh := leakHitsCore(f, "", loc, line, l, active, names, nameParts, st); len(lh) > 0 {
				for i := range lh {
					lh[i].line = lineNo
				}
				hits = append(hits, lh...)
			}
		}
		if trackBlocks {
			st, _ = scanCodePrefix(ext, st, fullLine)
		}
		if !hasNL {
			break
		}
		scanRem = rest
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
	line        int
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

func leakHitsCore(path, where string, locFn func() string, line string, l LeakSettings, patterns []Pattern, names []string, nameParts [][]string, st blockState) []leakHit {
	var out []leakHit
	loc := func() string {
		if locFn != nil {
			return locFn()
		}
		return where
	}
	for _, p := range patterns {
		if !mayMatch(p.lits, line) {
			continue
		}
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
			if p.Class == "HOSTNAME" && line != path && localProperty(path, line, start, end, st) {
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
			out = append(out, leakHit{Finding: Finding{p.Class, loc(), say + ": write the synthetic form, or admit it in " + l.AllowFile + " with why"}, path: path, token: tok})
		}
	}
	for _, sp := range nameSpansWith(line, names, nameParts) {
		tok := names[sp.entry-1]
		out = append(out, leakHit{Finding: Finding{"PRIVATE_NAME", loc(), fmt.Sprintf("names private-name entry %d (id %s): write a generic word (the hub, a build node, a seat), or admit the id in %s with why", sp.entry, leakID(tok, l), l.AllowFile)}, path: path, token: tok})
	}
	return out
}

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

// synthetic reports whether a token is a fixture's invention: an exact entry, or a glob entry whose "*" stands for any
// run of characters ("*@*.test" is every address under a .test domain, "noreply@*" every noreply sender). The walk is
// the export rules' own globMatch, so a "*" in the middle of an entry now stands too; the old hand-rolled test took a
// star only at one end, which is why "*@*.test" rang on every address under a reserved test TLD. Both sides are folded
// to lower case, as before.
func synthetic(tok string, list []string) bool {
	low := strings.ToLower(tok)
	for _, s := range list {
		if globMatch(strings.ToLower(s), low) {
			return true
		}
	}
	return false
}

// globMatch is mod.rs:361-384: "*" matches any run of characters, slashes too, and "?" one byte. The
// two-pointer walk holding the last star's position is the port's own; trailing stars swallow the rest. It
// stands here because the leak check's synthetic list and the export rules both read a glob, and this file
// is one a public copy builds alone (export/manifest.json), so the matcher must ship with the leak check
// (public_scan_test.go builds the public copy and fails on a name it does not hold).
func globMatch(pat, text string) bool {
	var p, t int
	starP, starT := -1, 0
	for t < len(text) {
		if p < len(pat) && (pat[p] == '?' || pat[p] == text[t]) {
			p++
			t++
		} else if p < len(pat) && pat[p] == '*' {
			starP, starT = p, t
			p++
		} else if starP >= 0 {
			p = starP + 1
			starT++
			t = starT
		} else {
			return false
		}
	}
	for p < len(pat) && pat[p] == '*' {
		p++
	}
	return p == len(pat)
}

// Only an unquoted local property in an expression, never another host suffix, never inside a multiline string or
// comment block, never inside an open string or comment on the line, and never bare JSX prose: a comment or prose
// text is not code, so a private-use name it holds is a machine's name and rings as before. A line whose trimmed start
// is "*" stands inside a block comment even when scanned in isolation.
func localProperty(path, line string, start, end int, st blockState) bool {
	if !strings.HasSuffix(line[start:end], ".local") {
		return false
	}
	ext := strings.ToLower(filepath.Ext(path))
	if !isLocalPropertyExt(ext) {
		return false
	}
	before := line[:start]
	if strings.HasPrefix(strings.TrimSpace(before), "*") {
		return false
	}
	if _, inQuoteOrComment := scanCodePrefix(ext, st, before); inQuoteOrComment {
		return false
	}
	if (ext == ".tsx" || ext == ".jsx") && (strings.ContainsAny(before, "\"'`") || inJSXText(before) || isProseParen(line, start)) {
		return false
	}
	if start > 0 && strings.ContainsRune("([{.", rune(line[start-1])) || end < len(line) && strings.ContainsRune("(.[)", rune(line[end])) {
		return true
	}
	// An assignment of a value to the property is the same property: a name, then blanks, then "=" and not "=>"
	// (an arrow, not an assignment), and the "=" stands at the start of a statement: nothing before it, as
	// "const x = 1" has none. A comparison carries the same "=" and reads the same. The shapes are written in
	// pieces (as this file's other test spells are) so this comment carries no private-use name whole.
	rest := line[end:]
	trim := strings.TrimLeft(rest, " \t")
	if strings.HasPrefix(trim, "=") && !strings.HasPrefix(trim, "=>") && strings.TrimSpace(before) == "" {
		return true // a statement-leading assignment or comparison, as "const x = 1" has nothing before it
	}
	return false
}

func isLocalPropertyExt(ext string) bool {
	switch ext {
	case ".ts", ".tsx", ".js", ".jsx", ".mjs", ".cjs", ".mts", ".cts", ".py", ".rs", ".go":
		return true
	}
	return false
}

type blockKind uint8

const (
	blockNone blockKind = iota
	blockComment
	blockBacktick
	blockPyTripleDbl
	blockPyTripleSgl
	blockRustRawStr
	blockRustStr // "...": in Rust an ordinary string runs on over line ends
	blockContDbl // "..." continued across a newline with a trailing backslash
	blockContSgl // '...' continued across a newline with a trailing backslash
)

type blockState struct {
	kind   blockKind
	hashes int
	tmpl   []int // the open braces inside each open ${ of a JS template, the innermost last
}

func (s blockState) inBlock() bool { return s.kind != blockNone }

// scanCodePrefix walks s starting from st, tracking multiline comments/strings (/* ... */, backtick raw/template
// literals, Python triple-quoted strings, Rust strings of both kinds) and single-line quotes/comments (while keeping Rust
// lifetimes like 'a / 'static and char literals like '"' out of open-quote state). The returned blockState carries
// only multiline constructs into subsequent lines; inQuoteOrComment reports whether the end of s sits inside any open
// string, raw/template literal, or comment, or may do so.
func scanCodePrefix(ext string, st blockState, s string) (blockState, bool) {
	st.tmpl = slices.Clone(st.tmpl)
	s = strings.TrimSuffix(s, "\r") // a CRLF file's line still ends in its backslash
	either := false                 // a "/>" stood here that can be a tag's end or a regex's start
	var quote byte
	if st.kind == blockContDbl {
		st.kind, quote = blockNone, '"'
	} else if st.kind == blockContSgl {
		st.kind, quote = blockNone, '\''
	}
	for i := 0; i < len(s); {
		switch st.kind {
		case blockComment:
			if ext == ".rs" && i+1 < len(s) && s[i] == '/' && s[i+1] == '*' {
				st.hashes++
				i += 2
			} else if i+1 < len(s) && s[i] == '*' && s[i+1] == '/' {
				if ext == ".rs" && st.hashes > 1 {
					st.hashes--
				} else {
					st.kind, st.hashes = blockNone, 0
				}
				i += 2
			} else {
				i++
			}
			continue
		case blockBacktick:
			if ext != ".go" && s[i] == '\\' {
				i += 2
			} else if ext != ".go" && s[i] == '$' && i+1 < len(s) && s[i+1] == '{' {
				st.kind, st.tmpl = blockNone, append(st.tmpl, 0)
				i += 2
			} else if s[i] == '`' {
				st.kind, st.hashes = blockNone, 0
				i++
			} else {
				i++
			}
			continue
		case blockPyTripleDbl:
			if s[i] == '\\' {
				i += 2
			} else if i+2 < len(s) && s[i] == '"' && s[i+1] == '"' && s[i+2] == '"' {
				st.kind, st.hashes = blockNone, 0
				i += 3
			} else {
				i++
			}
			continue
		case blockPyTripleSgl:
			if s[i] == '\\' {
				i += 2
			} else if i+2 < len(s) && s[i] == '\'' && s[i+1] == '\'' && s[i+2] == '\'' {
				st.kind, st.hashes = blockNone, 0
				i += 3
			} else {
				i++
			}
			continue
		case blockRustStr:
			if s[i] == '\\' {
				i += 2
			} else {
				if s[i] == '"' {
					st.kind, st.hashes = blockNone, 0
				}
				i++
			}
			continue
		case blockRustRawStr:
			if s[i] == '"' && hasRawHashes(s, i+1, st.hashes) {
				i += 1 + st.hashes
				st.kind, st.hashes = blockNone, 0
			} else {
				i++
			}
			continue
		}

		if quote != 0 {
			if s[i] == '\\' {
				if i+1 == len(s) && ext != ".go" {
					if quote == '"' {
						st.kind = blockContDbl
					} else {
						st.kind = blockContSgl
					}
					return st, true
				}
				i += 2
			} else if s[i] == quote {
				quote = 0
				i++
			} else {
				i++
			}
			continue
		}

		c := s[i]
		if ext == ".py" {
			if c == '#' {
				return st, true
			}
			if i+2 < len(s) && c == '"' && s[i+1] == '"' && s[i+2] == '"' {
				st = blockState{kind: blockPyTripleDbl}
				i += 3
				continue
			}
			if i+2 < len(s) && c == '\'' && s[i+1] == '\'' && s[i+2] == '\'' {
				st = blockState{kind: blockPyTripleSgl}
				i += 3
				continue
			}
			if c == '"' || c == '\'' {
				quote = c
			}
			i++
			continue
		}

		if c == '/' && i+1 < len(s) {
			if s[i+1] == '/' {
				return st, true
			}
			if s[i+1] == '*' {
				st.kind, st.hashes = blockComment, 1
				i += 2
				continue
			}
		}
		if ext == ".rs" {
			if c == 'r' {
				if hashes, nextI, ok := rustRawStringOpen(s, i); ok {
					st = blockState{kind: blockRustRawStr, hashes: hashes}
					i = nextI
					continue
				}
			}
			if c == '\'' {
				if nextI, ok := rustCharLiteralEnd(s, i); ok {
					i = nextI
					continue
				}
				i++
				continue
			}
			if c == '"' {
				st = blockState{kind: blockRustStr}
			}
			i++
			continue
		}
		if ext != ".go" {
			if c == '/' {
				end, unclear := jsRegexEnd(s, i, ext)
				either = either || unclear
				if end > 0 {
					i = end
					continue
				}
			}
			if n := len(st.tmpl); n > 0 && c == '{' {
				st.tmpl[n-1]++
			} else if n > 0 && c == '}' {
				if st.tmpl[n-1] == 0 {
					st.kind, st.tmpl = blockBacktick, st.tmpl[:n-1]
				} else {
					st.tmpl[n-1]--
				}
			}
			if st.inBlock() {
				i++
				continue
			}
		}
		if c == '`' {
			st.kind = blockBacktick
			i++
			continue
		}
		if c == '"' || c == '\'' {
			quote = c
		}
		i++
	}
	return st, either || st.inBlock() || quote != 0
}

// jsRegexEnd is where the JS regex literal that opens at s[i] ends, or 0 when the slash there divides or closes a
// JSX tag. Skipping text that is no regex loses the quote or comment in it and excuses the name behind. Where "/>" can
// be either (its tag may have opened on an earlier line, and React stands in .js too) it says so, and nothing behind
// it is excused.
func jsRegexEnd(s string, i int, ext string) (end int, either bool) {
	before := strings.TrimRight(s[:i], " \t")
	preKW := jsRegexPreKeyword(before)
	if before != "" && !strings.ContainsRune("(,=:[!&|?{};>", rune(before[len(before)-1])) && !preKW {
		return 0, false
	}
	if ext != ".ts" && ext != ".mts" && ext != ".cts" && i+1 < len(s) && s[i+1] == '>' {
		if inOpenJSXTag(before) {
			return 0, false // <A b={c}/>, <Fade in />, <List<T> />
		}
		if before == "" || preKW || strings.HasSuffix(before, "}") || strings.HasSuffix(before, ">") && !strings.HasSuffix(before, "=>") {
			return 0, true
		}
	}
	if strings.HasSuffix(before, "!") {
		if value := strings.TrimRight(before, "! \t"); value != "" && !jsRegexPreKeyword(value) {
			if last := value[len(value)-1]; isJSIdent(last) || strings.IndexByte(")]}", last) >= 0 {
				return 0, false // TypeScript's non-null "total! / n"
			}
		}
	}
	class := false
	for j := i + 1; j < len(s); j++ {
		switch {
		case s[j] == '\\':
			j++
		case s[j] == '[':
			class = true
		case s[j] == ']':
			class = false
		case s[j] == '/' && !class:
			return j + 1, false
		}
	}
	return 0, false
}

func jsRegexPreKeyword(before string) bool {
	i := len(before)
	for i > 0 && isJSIdent(before[i-1]) {
		i--
	}
	if strings.HasSuffix(strings.TrimRight(before[:i], " \t"), ".") {
		return false // a property: "o.in / n", "o. in / n"
	}
	switch before[i:] {
	case "return", "case", "throw", "yield", "await", "typeof", "void", "delete", "in", "of", "new", "else", "do":
		return true
	}
	return false
}

// inOpenJSXTag reports whether before ends inside an unclosed JSX opening tag at attribute level
// (not inside a prop's {...} expression or a generic <...> type argument).
func inOpenJSXTag(before string) bool {
	var quote byte
	inComment := false
	inTag := false
	braceDepth := 0
	angleDepth := 0
	for i := 0; i < len(before); {
		if inComment {
			if i+1 < len(before) && before[i] == '*' && before[i+1] == '/' {
				inComment = false
				i += 2
				continue
			}
			i++
			continue
		}
		if quote != 0 {
			if before[i] == '\\' {
				i += 2
			} else if before[i] == quote {
				quote = 0
				i++
			} else {
				i++
			}
			continue
		}
		c := before[i]
		if c == '/' && i+1 < len(before) {
			if before[i+1] == '/' {
				return false
			}
			if before[i+1] == '*' {
				inComment = true
				i += 2
				continue
			}
		}
		if c == '"' || c == '\'' || c == '`' {
			quote = c
			i++
			continue
		}
		if inTag {
			switch c {
			case '{':
				braceDepth++
			case '}':
				if braceDepth > 0 {
					braceDepth--
				}
			case '<':
				if braceDepth == 0 {
					angleDepth++
				}
			case '>':
				if braceDepth == 0 {
					if angleDepth > 0 {
						angleDepth--
					} else {
						inTag = false
					}
				}
			case ';':
				if braceDepth == 0 {
					inTag, angleDepth = false, 0
				}
			}
			i++
			continue
		}
		if c == '<' && i+1 < len(before) && before[i+1] != '/' && before[i+1] != '>' && isJSXOpenStart(before, i) {
			inTag = true
			braceDepth = 0
			angleDepth = 0
		}
		i++
	}
	return inTag && braceDepth == 0 && angleDepth == 0
}

// isJSIdent is whether b is part of a name: also of a private one (#in), and of one with letters outside ASCII.
func isJSIdent(b byte) bool {
	return isASCIIIdent(b) || b == '$' || b == '#' || b >= utf8.RuneSelf
}

func isASCIIIdent(b byte) bool {
	return (b >= 'A' && b <= 'Z') || (b >= 'a' && b <= 'z') || (b >= '0' && b <= '9') || b == '_'
}

func hasRawHashes(s string, from, n int) bool {
	if from+n > len(s) {
		return false
	}
	for k := 0; k < n; k++ {
		if s[from+k] != '#' {
			return false
		}
	}
	return true
}

func rustRawStringOpen(s string, i int) (hashes, nextI int, ok bool) {
	if i > 0 && isASCIIIdent(s[i-1]) {
		if !((s[i-1] == 'b' || s[i-1] == 'c') && (i == 1 || !isASCIIIdent(s[i-2]))) {
			return 0, 0, false
		}
	}
	j := i + 1
	for j < len(s) && s[j] == '#' {
		j++
	}
	if j < len(s) && s[j] == '"' {
		return j - (i + 1), j + 1, true
	}
	return 0, 0, false
}

func rustCharLiteralEnd(s string, i int) (int, bool) {
	if i+1 >= len(s) {
		return 0, false
	}
	if s[i+1] == '\\' {
		if i+2 >= len(s) {
			return 0, false
		}
		limit := min(len(s), i+16)
		for j := i + 3; j < limit; j++ {
			if s[j] == '\'' {
				return j + 1, true
			}
		}
		return 0, false
	}
	if s[i+1] == '\'' {
		return 0, false
	}
	_, size := utf8.DecodeRuneInString(s[i+1:])
	if i+1+size < len(s) && s[i+1+size] == '\'' {
		return i + 1 + size + 1, true
	}
	return 0, false
}

// inJSXText reports whether the end of before sits inside JSX element text (after a JSX opening tag's '>' and
// outside any '{...}' expression), ignoring strings and comments outside JSX text.
func inJSXText(before string) bool {
	var quote byte
	inComment := false
	inTag := false
	tagBraceDepth := 0
	var textFrames []int
	for i := 0; i < len(before); {
		if inComment {
			if i+1 < len(before) && before[i] == '*' && before[i+1] == '/' {
				inComment = false
				i += 2
			} else {
				i++
			}
			continue
		}
		if quote != 0 {
			if before[i] == '\\' {
				i += 2
			} else if before[i] == quote {
				quote = 0
				i++
			} else {
				i++
			}
			continue
		}
		c := before[i]
		inText := !inTag && len(textFrames) > 0 && textFrames[len(textFrames)-1] == 0
		if !inText {
			if c == '/' && i+1 < len(before) {
				if before[i+1] == '/' {
					return false
				}
				if before[i+1] == '*' {
					inComment = true
					i += 2
					continue
				}
			}
			if c == '"' || c == '\'' || c == '`' {
				quote = c
				i++
				continue
			}
		}
		if inTag {
			switch c {
			case '{':
				tagBraceDepth++
			case '}':
				if tagBraceDepth > 0 {
					tagBraceDepth--
				}
			case ',':
				if tagBraceDepth == 0 {
					inTag = false
				}
			case '>':
				if tagBraceDepth == 0 {
					selfClose := i > 0 && before[i-1] == '/'
					inTag = false
					if !selfClose {
						textFrames = append(textFrames, 0)
					}
				}
			}
			i++
			continue
		}
		if c == '<' && i+1 < len(before) {
			if before[i+1] == '/' {
				if closeAt := strings.IndexByte(before[i+2:], '>'); closeAt >= 0 {
					if len(textFrames) > 0 && textFrames[len(textFrames)-1] == 0 {
						textFrames = textFrames[:len(textFrames)-1]
					}
					i = i + 2 + closeAt + 1
					continue
				}
				return false
			}
			if isJSXOpenStart(before, i) {
				inTag = true
				tagBraceDepth = 0
				i++
				continue
			}
		}
		if len(textFrames) > 0 {
			switch c {
			case '{':
				textFrames[len(textFrames)-1]++
			case '}':
				if textFrames[len(textFrames)-1] > 0 {
					textFrames[len(textFrames)-1]--
				}
			}
		}
		i++
	}
	return !inTag && len(textFrames) > 0 && textFrames[len(textFrames)-1] == 0
}

func isJSXOpenStart(s string, i int) bool {
	if i > 0 {
		prev := s[i-1]
		if isASCIIIdent(prev) || prev == '$' || prev == ')' || prev == ']' {
			return false
		}
	}
	next := s[i+1]
	return next == '>' || (next >= 'A' && next <= 'Z') || (next >= 'a' && next <= 'z') || next == '_'
}

func isProseParen(line string, start int) bool {
	if start == 0 || (line[start-1] != '(' && line[start-1] != '[') {
		return false
	}
	before := line[:start-1]
	trimmed := strings.TrimRight(before, " \t")
	if len(trimmed) == len(before) || len(trimmed) == 0 {
		return false
	}
	// A label's colon ("Host:") and a sentence's period ("Server is down.") are not part of the word:
	// skip the trailing punctuation before the scan. A period never ends the scan as code: this guard
	// only runs where the name stands behind "(" or "[", so a member receiver ("o.lo" + "cal") never
	// reaches it — the character before the name is the bracket, never a period.
	scanEnd := len(trimmed)
	for scanEnd > 0 && !isASCIIIdent(trimmed[scanEnd-1]) {
		scanEnd--
	}
	if scanEnd == 0 {
		return false
	}
	wordStart := scanEnd
	for wordStart > 0 && isASCIIIdent(trimmed[wordStart-1]) {
		wordStart--
	}
	switch trimmed[wordStart:scanEnd] {
	case "if", "while", "for", "switch", "return", "yield", "await", "throw", "typeof", "delete", "void",
		"in", "of", "case", "else", "new", "export", "default", "from", "import", "extends", "instanceof":
		return false
	}
	return true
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
			bad = "admits a private name by its id, never the name (first 12 hex digits of sha256 of the word in small letters: printf NAME | sha256sum | cut -c1-12)"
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
