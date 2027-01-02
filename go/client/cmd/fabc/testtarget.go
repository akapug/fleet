package main

// A test job that names a cargo test target its tree does not have waits for a node and then runs nothing. This reads
// the command and the tree being sent, and names the targets there are before anything is sent. It refuses only what it
// is sure of: a command, manifest or crate it cannot read passes unchanged.

import (
	"fmt"
	"os"
	"os/exec"
	"path"
	"path/filepath"
	"regexp"
	"slices"
	"strings"

	"github.com/akapug/fleet/client/internal/byname"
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

// testTargets is the test targets of the one package named crate in tree, and tests is that package's tests folder;
// ok is false when there is no such one package or its manifest cannot be read.
func testTargets(repo, tree, crate string) (targets []string, tests string, ok bool) {
	found, err := fabd.Git(repo, "grep", "--full-name", "-l", "-E", `^[[:space:]]*name[[:space:]]*=[[:space:]]*["']`+crate+`["']`,
		tree, "--", ":(top,glob)**/Cargo.toml")
	if err != nil {
		return nil, "", false
	}
	matches := 0
	for _, line := range strings.Split(found, "\n") {
		_, manifest, cut := strings.Cut(strings.TrimSpace(line), ":")
		if !cut {
			continue
		}
		text, err := fabd.Git(repo, "show", tree+":"+manifest)
		if err != nil {
			return nil, "", false
		}
		name, declared, auto, readable := readManifest(text)
		if !readable {
			return nil, "", false
		}
		if name != crate {
			continue
		}
		matches++
		targets = declared
		tests = path.Join(path.Dir(manifest), "tests")
		if !auto {
			continue
		}
		dir := tests + "/"
		files, err := fabd.Git(repo, "ls-tree", "--full-tree", "-r", "--name-only", tree, "--", dir)
		if err != nil {
			return nil, "", false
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
	return slices.Compact(targets), tests, matches == 1 && len(targets) > 0
}

func holdsTarget(repo, tree, tests, module string) []string {
	found, err := fabd.Git(repo, "grep", "--full-name", "-l", "-E",
		`^[[:space:]]*((pub|pub\([a-z_]+\))[[:space:]]+)?mod[[:space:]]+`+regexp.QuoteMeta(module)+`[[:space:]]*;`,
		tree, "--", tests)
	if err != nil {
		return nil
	}
	var holders []string
	for _, line := range strings.Split(found, "\n") {
		_, file, cut := strings.Cut(strings.TrimSpace(line), ":")
		if !cut {
			continue
		}
		rel := strings.TrimPrefix(file, tests+"/")
		if stem, main := strings.CutSuffix(rel, "/main.rs"); main && !strings.Contains(stem, "/") {
			holders = append(holders, stem)
		} else if stem, source := strings.CutSuffix(rel, ".rs"); source && !strings.Contains(stem, "/") {
			holders = append(holders, stem)
		}
	}
	return slices.Compact(holders)
}

// missingTestTarget is the refusal for a command that names a test target tree does not have, or "".
func missingTestTarget(repo, tree string, command []string) string {
	for _, ask := range testAsks(command) {
		targets, tests, ok := testTargets(repo, tree, ask.crate)
		if !ok {
			continue
		}
		for _, name := range ask.names {
			if slices.Contains(targets, name) {
				continue
			}
			list := strings.Join(targets, ", ")
			var holds []string
			for _, target := range holdsTarget(repo, tree, tests, name) {
				if slices.Contains(targets, target) {
					holds = append(holds, target)
				}
			}
			if len(holds) > 0 {
				// Two targets may hold the same module: both are named, and neither is asked about.
				flags, joined, word := "", strings.Join(holds, " and "), "target"
				if len(holds) > 1 {
					word = "targets"
				}
				for _, target := range holds {
					flags += " --test " + target
				}
				return fmt.Sprintf("fab: REFUSED, nothing sent: %s has no test target named %s (its targets are %s). "+
					"%s is part of the %s %s: cargo test -p %s%s %s::<test>, and give the filter as the test's own "+
					"name, with no target in front of it",
					ask.crate, name, list, name, word, joined, ask.crate, flags, name)
			}
			// Nothing holds the module, or git did not answer: today's words, and no proposal.
			return fmt.Sprintf("fab: REFUSED, nothing sent: %s has no test target named %s (its targets are %s). Run one "+
				"of them, and give the filter as the test's own name, with no target in front of it",
				ask.crate, name, list)
		}
	}
	return ""
}

// machineDirs names the directories every machine of the fleet holds: the standard system roots, and the fleet home,
// where a node keeps a home of its own. A word under one is not proved to be missing on a node, so it passes. /tmp is
// left out on purpose: every machine holds /tmp and none holds another one's files in it, so a plain file there is
// this machine's alone.
var machineDirs = []string{"/bin", "/boot", "/dev", "/etc", "/home", "/lib", "/lib32", "/lib64", "/libx32", "/media",
	"/mnt", "/opt", "/proc", "/root", "/run", "/sbin", "/srv", "/sys", "/usr", "/var"}

// under reports whether p is dir itself or a path inside it.
func under(p, dir string) bool {
	rel, err := filepath.Rel(dir, p)
	return err == nil && rel != ".." && !strings.HasPrefix(rel, "../")
}

var testFlagNames = []string{"artifact", "booking", "cancel-on-exit", "client-root", "compiler-use", "cores",
	"cores-exact", "cores-max", "detach", "exact", "exclude-host", "executor", "fabd-repo", "fallback",
	"focus", "independent-of-key", "input", "isolated-home", "isolated-network", "isolated-toolchain",
	"job-id", "json", "key", "kind", "memory-gb", "no-answer-reuse", "no-supersede", "open-home", "p0", "plan",
	"priority", "project", "push-qualification-json", "quiet", "quiet-node", "ref", "repo", "require", "research",
	"role", "scratch-gb", "secret", "send", "send-loose", "serves", "slots", "strict", "suite", "supersede-key",
	"wall-min"}

// slippedFlag names the flag a command's first word means with its dashes put back, or "". The words must hold a second
// lone "--" after it: `-- patch -p1 < x` is the patch program and its own redirect, and passes. The corrected line is
// given whole, so a caller can paste it; the flags of the line that was typed are not carried, for they stand where
// they belong and are not what slipped.
func slippedFlag(command []string) string {
	if len(command) < 2 || command[0] == "" || strings.HasPrefix(command[0], "-") {
		return ""
	}
	name := command[0]
	if !slices.Contains(testFlagNames, name) {
		return ""
	}
	// A name that is a program of PATH is that program: `-- docker run --rm IMG` and `-- host -a example.com` are
	// commands, not a flag whose dashes slipped.
	if _, err := exec.LookPath(name); err == nil {
		return ""
	}
	rest := command[1:]
	i := slices.Index(rest, "--")
	if i < 0 {
		return ""
	}
	// The word after the slipped name is its value: a word that holds a blank is a command of its own, not a value.
	if i == 0 || strings.ContainsAny(rest[0], " \t") {
		return ""
	}
	fixed := append([]string{"fab test", "--" + name, rest[0]}, flagWords(rest[1:i])...)
	if tail := rest[i+1:]; len(tail) > 0 {
		fixed = append(fixed, "--")
		for _, word := range tail {
			fixed = append(fixed, byname.Quote(word))
		}
	}
	return fmt.Sprintf("fab test: REFUSED, nothing sent: %s has a space: write --%s. This is the call that works:\n  %s",
		name, name, strings.Join(fixed, " "))
}

// flagWords puts the dashes back on the words of a slipped flag line: a bare flag name becomes --NAME, and a word that
// already holds a dash stands as it is.
func flagWords(words []string) []string {
	out := make([]string, len(words))
	for i, word := range words {
		if !strings.HasPrefix(word, "-") && slices.Contains(testFlagNames, word) {
			out[i] = "--" + word
		} else {
			out[i] = word
		}
	}
	return out
}

// hubOnlyPath is the refusal for a word of the command that names a plain file of this machine and nothing a node
// holds, or "". It refuses only what it is sure of: a word that is not absolute, holds a shell word this does not
// spell out, or names a directory, a link, a path a node may hold too, passes unchanged.
func hubOnlyPath(repoDir, inputPath string, command []string) string {
	root, err := filepath.Abs(repoDir)
	if err != nil {
		return ""
	}
	var sent string
	if inputPath != "" {
		if abs, err := filepath.Abs(inputPath); err == nil {
			sent = abs
		}
	}
	for _, text := range everyCommandWord(command) {
		if !strings.HasPrefix(text, "/") || strings.ContainsAny(text, " \t$~*?[]{}!&;|<>()'\"\\") {
			continue
		}
		st, err := os.Lstat(text)
		if err != nil || !st.Mode().IsRegular() {
			continue
		}
		if under(text, root) || sent != "" && under(text, sent) {
			continue
		}
		there := slices.ContainsFunc(machineDirs, func(dir string) bool { return under(text, dir) })
		if there {
			continue
		}
		return fmt.Sprintf("fab: REFUSED, nothing sent: %s is a file of this machine and no node holds it, so the job "+
			"would end 127 on it; the working form is: fab test --input %s -- bash -c 'bash \"$FAB_INPUT_DIR\"/%s' (your program in place of bash; only a shell fills the variable in)",
			text, text, path.Base(text))
	}
	return ""
}

func inputDirNote(inputPath string, command []string) string {
	if inputPath == "" {
		return ""
	}
	sent, err := filepath.Abs(inputPath)
	if err != nil {
		return ""
	}
	for _, text := range everyCommandWord(command) {
		if !strings.HasPrefix(text, "/") || strings.ContainsAny(text, " \t$~*?[]{}!&;|<>()'\"\\") || !under(text, sent) {
			continue
		}
		rel, err := filepath.Rel(sent, text)
		if err != nil {
			continue
		}
		return fmt.Sprintf("fab test: %s is under the --input folder, and a node holds that folder at $FAB_INPUT_DIR, "+
			"so where it is not this machine the working form is the whole line:\n"+
			"  fab test --input %s -- bash -c 'bash \"$FAB_INPUT_DIR/%s\"'", inputPath, inputPath, rel)
	}
	return ""
}

func notExecutable(repoDir, tip string, command []string, readyCall string) string {
	if len(command) == 0 || strings.HasPrefix(command[0], "-") || strings.ContainsAny(command[0], " \t") {
		return ""
	}
	first := command[0]
	// Only a word that is a PATH: a bare word may be a program of PATH that shares a name with a file here.
	if !strings.Contains(first, "/") && !strings.HasPrefix(first, "./") {
		return ""
	}
	rel := strings.TrimPrefix(first, "./")
	if strings.HasPrefix(first, "/") {
		root, err := filepath.Abs(repoDir)
		if err != nil {
			return ""
		}
		if !under(first, root) {
			return ""
		}
		if rel, err = filepath.Rel(root, first); err != nil {
			return ""
		}
	}
	key := strings.TrimRight(rel, "/")
	if key == "" || key == "." {
		return folderRefusal(repoDir, tip, rel)
	}
	out, err := fabd.Git(repoDir, "ls-tree", "--full-tree", tip, "--", key)
	if err != nil {
		return ""
	}
	for _, line := range strings.Split(out, "\n") {
		fields := strings.Fields(line)
		if len(fields) < 4 || fields[3] != key {
			continue
		}
		mode, kind := fields[0], fields[1]
		if kind == "tree" {
			return folderRefusal(repoDir, tip, rel)
		}
		// Only a blob git holds as not executable.
		if kind != "blob" || mode != "100644" {
			return ""
		}
		runner := runnerFor(key)
		if runner != "" {
			runner = "; name what runs it, for example: " + runner
		} else {
			runner = "; name the program that runs this file, or say how one test file of the kind is run for this" +
				" project: the setting test.by_name, each word \"ENDING=COMMAND\", {files} the files of that ending" +
				" asked and {sha} the commit this job ships, read before the built-in guess"
		}
		tail := ""
		if readyCall != "" {
			tail = ". This is the call that works, whole, ready to copy:\n  " + readyCall
		}
		return fmt.Sprintf("fab: REFUSED, nothing sent: %s is a file of the repository and not a program (git holds it "+
			"as mode %s), so the node could only run it under bwrap and answer Permission denied%s%s", rel, mode, runner, tail)
	}
	return ""
}

func folderRefusal(repoDir, tip, rel string) string {
	// What the caller typed may carry a trailing slash, and git holds the folder without one: the read is under
	// rel+"/", so a word spelled `apps/web/` reads what `apps/web` does.
	how := ""
	goFiles := false
	folder := strings.TrimRight(rel, "/")
	for _, name := range treeFiles(repoDir, tip, folder) {
		switch path.Base(name) {
		case "vitest.config.ts", "vitest.config.mts", "vitest.config.js", "vitest.config.mjs",
			"vitest.config.cjs", "vitest.config.cts", "vitest.workspace.ts", "vitest.workspace.js",
			"package.json":
			if folder == "" || folder == "." {
				how = "npx vitest run"
			} else {
				how = "npx vitest run --root " + folder
			}
		case "go.mod":
			if folder == "" || folder == "." {
				how = "go test ./..."
			} else {
				how = "go -C " + folder + " test ./..."
			}
		case "Cargo.toml":
			if text, err := fabd.Git(repoDir, "show", tip+":"+name); err == nil {
				if crate, _, _, _ := readManifest(text); cargoName.MatchString(crate) {
					how = "cargo test -p " + crate
				}
			}
		}
		if path.Ext(name) == ".go" {
			goFiles = true
		}
		if how != "" {
			break
		}
	}
	if how == "" && goFiles {
		if folder == "" || folder == "." {
			how = "go test ./..."
		} else {
			how = "go test ./" + folder + "/..."
		}
	}
	if how == "" {
		how = "; name what runs its tests"
	} else {
		how = "; name what runs its tests, for example: " + how
	}
	return fmt.Sprintf("fab: REFUSED, nothing sent: %s is a folder of the repository and not a program, so the node "+
		"could only run it under bwrap and answer Permission denied%s", rel, how)
}

// treeFiles names the direct children git holds in folder (never nested subdirectories' manifests), and nothing when
// git does not answer or the folder holds none.
func treeFiles(repoDir, tip, folder string) []string {
	args := []string{"ls-tree", "--full-tree", "--name-only", tip}
	if folder != "" && folder != "." {
		args = append(args, "--", folder+"/")
	}
	out, err := fabd.Git(repoDir, args...)
	if err != nil {
		return nil
	}
	var files []string
	for _, line := range strings.Split(out, "\n") {
		if name := strings.TrimSpace(line); name != "" {
			files = append(files, name)
		}
	}
	return files
}

// runnerFor names the program that runs a file of this kind, or "" for one this does not know.
func runnerFor(name string) string {
	switch path.Ext(name) {
	case ".sh", ".bash":
		return "bash " + name
	case ".py":
		return "python3 " + name
	case ".rb":
		if base := path.Base(name); strings.HasSuffix(base, "_spec.rb") || strings.HasSuffix(base, "_test.rb") {
			return "bundle exec rspec " + name
		}
		return "ruby " + name
	case ".js", ".mjs", ".cjs":
		return "node " + name
	case ".ts", ".tsx":
		return "npx tsx " + name
	}
	return ""
}

func scriptMakes(words []shellWord) []string {
	var made []string
	for i, word := range words {
		text := word.text
		if word.redirect {
			if k := strings.LastIndexByte(text, '>'); k >= 0 {
				if rest := text[k+1:]; rest != "" {
					made = append(made, rest)
				}
			}
			if strings.HasSuffix(text, ">") && i+1 < len(words) {
				made = append(made, words[i+1].text)
			}
		}
		if strings.HasPrefix(text, "-") {
			flag, value, joined := strings.Cut(text, "=")
			if flag == "--output" || flag == "--out" || flag == "-o" {
				if joined {
					made = append(made, value)
				} else if i+1 < len(words) {
					made = append(made, words[i+1].text)
				}
			}
			continue
		}
		if !isProgramWord(words, i) {
			// `pip install -r FILE` reads its file: install is a word of pip there, not a program that makes one.
			continue
		}
		switch path.Base(text) {
		case "tee", "touch", "mkdir", "truncate", "mktemp":
			for _, next := range words[i+1:] {
				if !strings.HasPrefix(next.text, "-") {
					made = append(made, next.text)
				}
			}
		case "cp", "mv", "ln", "install":
			target := slices.ContainsFunc(words[i+1:], func(w shellWord) bool {
				return w.text == "-t" || w.text == "--target-directory" || strings.HasPrefix(w.text, "--target-directory=")
			})
			var last string
			for j := i + 1; j < len(words); j++ {
				switch next := words[j]; {
				case next.redirect:
					// A redirect is no operand, and neither is the file a bare `>` or `<` names after it.
					if strings.HasSuffix(next.text, ">") || strings.HasSuffix(next.text, "<") {
						j++
					}
				case !strings.HasPrefix(next.text, "-"):
					last = next.text
				}
			}
			if last != "" && !target {
				made = append(made, last)
			}
		}
	}
	return made
}

// wrappers are the words a command may open with before the name of its program.
var wrappers = []string{"sudo", "env", "command", "nohup", "nice", "time", "exec", "builtin"}

// isProgramWord says whether words[i] names the program of its command: it is the first word, or every word before it is
// a wrapper or an assignment (`FOO=1 cp a b`). A word that is an operand of another program is none (`pip install -r f`).
func isProgramWord(words []shellWord, i int) bool {
	for _, before := range words[:i] {
		if !slices.Contains(wrappers, path.Base(before.text)) && !strings.Contains(before.text, "=") {
			return false
		}
	}
	return true
}

func commandsOf(words []shellWord) [][]shellWord {
	out := [][]shellWord{words}
	for i, word := range words {
		if i+2 >= len(words) || word.redirect || words[i+1].redirect || words[i+2].redirect {
			continue
		}
		if !shellNames.MatchString(path.Base(word.text)) || !shellFlag.MatchString(words[i+1].text) {
			continue
		}
		if inner, ok := shellSegments(words[i+2].text); ok {
			for _, segment := range inner {
				out = append(out, commandsOf(segment)...)
			}
		}
	}
	return out
}

// shellNames the shells a script may hand a nested script to.
var shellNames = regexp.MustCompile(`^(?:/(?:usr/)?s?bin/)?(?:bash|sh|dash|zsh|ksh)(?:\d+(?:\.\d+)*)?$`)

// shellFlag is the flag of a nested script: -c and its long and joined forms, nothing that takes a file of its own.
var shellFlag = regexp.MustCompile(`^-[A-Za-z]*c$`)

func nestedScript(words []shellWord) []shellWord {
	var out []shellWord
	for i, word := range words {
		out = append(out, word)
		if i+2 >= len(words) || word.redirect || words[i+1].redirect || words[i+2].redirect {
			continue
		}
		if !shellNames.MatchString(path.Base(word.text)) || !shellFlag.MatchString(words[i+1].text) {
			continue
		}
		if inner, ok := shellSegments(words[i+2].text); ok {
			var flat []shellWord
			for _, segment := range inner {
				flat = append(flat, nestedScript(segment)...)
			}
			out = append(out, flat...)
		}
	}
	return out
}

func everyCommandWord(command []string) []string {
	words := slices.Clone(command)
	if segments, ok := commandSegments(command); ok {
		var flat []shellWord
		for _, segment := range segments {
			flat = append(flat, nestedScript(segment)...)
		}
		var made []string
		for _, segment := range segments {
			for _, one := range commandsOf(segment) {
				made = append(made, scriptMakes(one)...)
			}
		}
		for _, word := range flat {
			if !slices.Contains(made, word.text) {
				words = append(words, word.text)
			}
		}
	}
	return words
}
