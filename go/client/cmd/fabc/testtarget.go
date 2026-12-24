package main

// A test job that names a cargo test target its tree does not have waits for a node and then runs nothing. This reads
// the command and the tree being sent, and names the targets there are before anything is sent. It refuses only what it
// is sure of: a command, manifest or crate it cannot read passes unchanged.

import (
	"fmt"
	"path"
	"regexp"
	"slices"
	"strings"

	"github.com/akapug/fleet/client/internal/fabd"
)

var cargoName = regexp.MustCompile(`^[A-Za-z0-9_-]+$`)

// shellWord is one word of a script; redirect marks one that reads or writes a file.
type shellWord struct {
	text     string
	redirect bool
}

// shellSegments splits a script at ; & | and newlines. ok is false on anything it does not follow: an escape, a
// substitution, a subshell, a here-document or an open quote.
func shellSegments(script string) (segments [][]shellWord, ok bool) {
	var words []shellWord
	var word strings.Builder
	var quote rune
	have, redirect := false, false
	end := func() {
		if have {
			words = append(words, shellWord{word.String(), redirect})
		}
		word.Reset()
		have, redirect = false, false
	}
	cut := func() {
		end()
		if len(words) > 0 {
			segments = append(segments, words)
		}
		words = nil
	}
	runes := []rune(strings.ReplaceAll(script, "\\\n", " "))
	for i := 0; i < len(runes); i++ {
		c := runes[i]
		if quote != 0 {
			if c == quote {
				quote = 0
			} else if quote == '"' && (c == '`' || c == '\\' || c == '$' && i+1 < len(runes) && runes[i+1] == '(') {
				return nil, false
			} else {
				word.WriteRune(c)
			}
			continue
		}
		switch c {
		case '\'', '"':
			quote, have = c, true
		case '\\', '`', '(', ')':
			return nil, false
		case ' ', '\t':
			end()
		case ';', '\n', '|':
			cut()
		case '&':
			// The & of 2>&1 and &>FILE belongs to its redirect.
			if redirect && strings.HasSuffix(word.String(), ">") || i+1 < len(runes) && runes[i+1] == '>' {
				word.WriteRune(c)
				have = true
			} else {
				cut()
			}
		case '#':
			if have {
				word.WriteRune(c)
				continue
			}
			for i+1 < len(runes) && runes[i+1] != '\n' {
				i++
			}
		case '<', '>':
			if c == '<' && i+1 < len(runes) && runes[i+1] == '<' {
				return nil, false
			}
			word.WriteRune(c)
			have, redirect = true, true
		default:
			word.WriteRune(c)
			have = true
		}
	}
	if quote != 0 {
		return nil, false
	}
	cut()
	return segments, true
}

func commandSegments(command []string) ([][]shellWord, bool) {
	if len(command) == 0 {
		return nil, false
	}
	if shell := path.Base(command[0]); shell == "bash" || shell == "sh" {
		for i := 1; i+1 < len(command); i++ {
			switch arg := command[i]; {
			case strings.HasPrefix(arg, "-") && !strings.HasPrefix(arg, "--") && strings.HasSuffix(arg, "c"):
				return shellSegments(command[i+1])
			case !strings.HasPrefix(arg, "-") && arg != "pipefail":
				return nil, false
			}
		}
		return nil, false
	}
	words := make([]shellWord, len(command))
	for i, arg := range command {
		words[i] = shellWord{text: arg}
	}
	return [][]shellWord{words}, true
}

// testAsk is one `cargo test -p CRATE --test NAME...`.
type testAsk struct {
	crate string
	names []string
}

// testAsks reads the asks a command makes while the tree is still the one sent: it stops at the first step that could
// change a file or leave the tree.
func testAsks(command []string) (asks []testAsk) {
	segments, ok := commandSegments(command)
	if !ok {
		return nil
	}
	for _, segment := range segments {
		words, redirected := []string{}, false
		for _, w := range segment {
			words, redirected = append(words, w.text), redirected || w.redirect
		}
		for len(words) > 0 {
			if head := words[0]; strings.Contains(head, "=") && !strings.HasPrefix(head, "-") || head == "env" || head == "time" {
				words = words[1:]
			} else if head == "timeout" && len(words) > 1 && !strings.HasPrefix(words[1], "-") {
				words = words[2:]
			} else if head == "nice" && len(words) > 2 && words[1] == "-n" {
				words = words[3:]
			} else {
				break
			}
		}
		if len(words) == 0 {
			if redirected {
				return asks
			}
			continue
		}
		switch words[0] {
		case "cd":
			if len(words) != 2 || redirected || strings.HasPrefix(words[1], "/") || strings.HasPrefix(words[1], "-") ||
				strings.ContainsAny(words[1], "$~*?") || slices.Contains(strings.Split(words[1], "/"), "..") {
				return asks
			}
		case "echo", "export", "set", "true":
			if redirected {
				return asks
			}
		case "cargo":
			rest := words[1:]
			for len(rest) > 0 && (strings.HasPrefix(rest[0], "+") || rest[0] == "-q" || rest[0] == "--locked" || rest[0] == "--offline") {
				rest = rest[1:]
			}
			if len(rest) == 0 {
				return asks
			}
			switch rest[0] {
			case "build", "check", "clippy":
			case "test":
				if ask, ok := readTestAsk(rest[1:]); ok {
					asks = append(asks, ask)
				}
			default:
				return asks
			}
		default:
			return asks
		}
	}
	return asks
}

func readTestAsk(args []string) (testAsk, bool) {
	var crates, names []string
	for i := 0; i < len(args) && args[i] != "--"; i++ {
		arg := args[i]
		flag, value, joined := strings.Cut(arg, "=")
		take := func() string {
			if !joined && i+1 < len(args) {
				i++
				value = args[i]
			}
			return value
		}
		switch {
		case strings.Contains(arg, "$"), flag == "--manifest-path", flag == "--workspace", flag == "--all":
			return testAsk{}, false
		case flag == "-p" || flag == "--package":
			crates = append(crates, take())
		case strings.HasPrefix(arg, "-p") && !strings.HasPrefix(arg, "--"):
			crates = append(crates, arg[2:])
		case flag == "--test":
			names = append(names, take())
		}
	}
	if len(crates) != 1 || len(names) == 0 || !cargoName.MatchString(crates[0]) {
		return testAsk{}, false
	}
	for _, name := range names {
		if !cargoName.MatchString(name) {
			return testAsk{}, false
		}
	}
	return testAsk{crates[0], names}, true
}

// readManifest reads the package name, its [[test]] names and whether tests/ is searched. ok is false for a [[test]]
// with no name it can read.
func readManifest(text string) (name string, declared []string, auto, ok bool) {
	auto = true
	section, named := "", true
	for _, line := range strings.Split(text, "\n") {
		line = strings.TrimSpace(line)
		if strings.HasPrefix(line, "[") {
			if !named {
				return "", nil, false, false
			}
			section, _, _ = strings.Cut(line, "#")
			section = strings.TrimSpace(section)
			named = section != "[[test]]"
			continue
		}
		key, value, found := strings.Cut(line, "=")
		if !found {
			continue
		}
		key, value = strings.TrimSpace(key), strings.TrimSpace(value)
		literal := ""
		if len(value) > 1 && (value[0] == '"' || value[0] == '\'') {
			literal, _, _ = strings.Cut(value[1:], value[:1])
		}
		switch {
		case section == "[package]" && key == "name":
			name = literal
		case section == "[package]" && key == "autotests":
			auto = !strings.HasPrefix(value, "false")
		case section == "[[test]]" && key == "name" && literal != "":
			declared, named = append(declared, literal), true
		}
	}
	return name, declared, auto, named
}

// testTargets is the test targets of the one package named crate in tree; ok is false when there is no such one package
// or its manifest cannot be read.
func testTargets(repo, tree, crate string) (targets []string, ok bool) {
	found, err := fabd.Git(repo, "grep", "--full-name", "-l", "-E", `^[[:space:]]*name[[:space:]]*=[[:space:]]*["']`+crate+`["']`,
		tree, "--", ":(top,glob)**/Cargo.toml")
	if err != nil {
		return nil, false
	}
	matches := 0
	for _, line := range strings.Split(found, "\n") {
		_, manifest, cut := strings.Cut(strings.TrimSpace(line), ":")
		if !cut {
			continue
		}
		text, err := fabd.Git(repo, "show", tree+":"+manifest)
		if err != nil {
			return nil, false
		}
		name, declared, auto, readable := readManifest(text)
		if !readable {
			return nil, false
		}
		if name != crate {
			continue
		}
		matches++
		targets = declared
		if !auto {
			continue
		}
		dir := path.Join(path.Dir(manifest), "tests") + "/"
		files, err := fabd.Git(repo, "ls-tree", "--full-tree", "-r", "--name-only", tree, "--", dir)
		if err != nil {
			return nil, false
		}
		for _, file := range strings.Split(files, "\n") {
			rel := strings.TrimPrefix(strings.TrimSpace(file), dir)
			if stem, main := strings.CutSuffix(rel, "/main.rs"); main && !strings.Contains(stem, "/") {
				targets = append(targets, stem)
			} else if stem, source := strings.CutSuffix(rel, ".rs"); source && !strings.Contains(stem, "/") {
				targets = append(targets, stem)
			}
		}
	}
	slices.Sort(targets)
	return slices.Compact(targets), matches == 1 && len(targets) > 0
}

// missingTestTarget is the refusal for a command that names a test target tree does not have, or "".
func missingTestTarget(repo, tree string, command []string) string {
	for _, ask := range testAsks(command) {
		targets, ok := testTargets(repo, tree, ask.crate)
		if !ok {
			continue
		}
		for _, name := range ask.names {
			if !slices.Contains(targets, name) {
				return fmt.Sprintf("fab: REFUSED, nothing sent: %s has no test target named %s (targets: %s); a file built into one of them runs as --test SUITE -- %s::",
					ask.crate, name, strings.Join(targets, ", "), name)
			}
		}
	}
	return ""
}
