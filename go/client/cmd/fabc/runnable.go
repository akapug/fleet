package main


import (
	"fmt"
	"os"
	"os/exec"
	"path"
	"strconv"
	"strings"

	"github.com/akapug/fleet/client/internal/byname"
)

// byName is the ready line for every case here: `fab test NAME` finds the test in the tree it ships and builds the
// command for its crate, package or folder (internal/byname), so no flag and no folder is typed by hand.
const byName = "Name the test instead: fab test NAME (it finds the test in the tree this job ships and builds the command), or hand the shell the command: fab test -- sh -c 'cd rust && cargo test ...'"

// testName is the name a command holds for `fab test NAME`: the last word that is no flag and no `--`. A flag or a
// package (-p x, --manifest-path F) is never read as a name; a command that holds none keeps NAME.
func testName(command []string) string {
	for i := len(command) - 1; i >= 0; i-- {
		w := command[i]
		if w == "--" || strings.HasPrefix(w, "-") {
			continue
		}
		return w
	}
	return ""
}

// readyLine is the one line to type instead: the command's own name when it finds a test in the tree the job ships,
// else the two forms with no name in them.
func readyLine(repo, tip string, command []string) string {
	if name := testName(command); name != "" && byname.Word(name) {
		if _, _, err := byname.Command(repo, tip, "", []string{name}); err == nil {
			return "Name the test instead: fab test " + name
		}
	}
	return byName
}

func readyCommand(defaultKind string, words []string) string {
	verb := "test"
	switch defaultKind {
	case "CARGO_BUILD":
		verb = "build"
	case "BUILD":
		verb = "run"
	}
	quoted := make([]string, len(words))
	for i, w := range words {
		quoted[i] = readyWord(w)
	}
	return "fab " + verb + " " + strings.Join(quoted, " ")
}

// readyWord quotes a word that holds a space (or a quote) so the line runs whole when pasted: `"a b"`, never `a b`.
func readyWord(w string) string {
	if w == "" || !strings.ContainsAny(w, " \t\"'") {
		return w
	}
	return strconv.Quote(w)
}

func readyWhole(words []string) bool {
	if len(words) == 0 {
		return false
	}
	for _, w := range words {
		if strings.HasPrefix(w, "-") || strings.ContainsAny(w, " \n\t\"'") {
			return false
		}
	}
	return true
}

// unrunnable is the refusal for a job command whose first word cannot run, or "".
func unrunnable(repo, tip string, command []string) string {
	if len(command) == 0 {
		return ""
	}
	first := command[0]
	if strings.HasPrefix(first, "-") {
		return fmt.Sprintf("fab test: REFUSED, nothing sent: the first word after --, %q, is a flag, not a program, so the node could only answer command not found. %s", first, readyLine(repo, tip, command))
	}
	// A path (./run.sh, /usr/bin/x) is a command this does not read: it passes. So does own-kernel, the node's (probe=own-kernel).
	if first == "own-kernel" || strings.Contains(first, "/") && !strings.ContainsAny(first, " \t") {
		return ""
	}
	if strings.ContainsAny(first, " \t") {
		if _, err := exec.LookPath(first); err == nil {
			return ""
		}
		if out, err := exec.Command("git", "-C", repo, "ls-tree", "--name-only", "--full-tree", tip, "--", first).Output(); err == nil && len(out) > 0 {
			return ""
		}
		if st, err := os.Stat(first); err == nil && st.Mode().IsRegular() {
			return ""
		}
		return fmt.Sprintf("fab test: REFUSED, nothing sent: the first word after --, %q, holds a blank and is no file in the tree this job ships, so the node could only answer command not found. %s", first, byName)
	}
	if _, err := exec.LookPath(first); err == nil {
		return ""
	}
	if byname.Program(first) {
		return ""
	}
	// Not on this PATH: is it a file in the tree the job ships?
	out, err := exec.Command("git", "-C", repo, "ls-tree", "--name-only", "--full-tree", tip, "--", first).Output()
	if err != nil || len(out) > 0 {
		return ""
	}
	return fmt.Sprintf("fab test: REFUSED, nothing sent: %q is no program on PATH and no file in the tree this job ships, so the node could only answer command not found. %s", first, readyLine(repo, tip, command))
}

// manifestNeed is the file a command's --manifest-path / -C points at, or `root` when it names none. asked says the
// command named one. pass is true when it points somewhere this cannot read — a folder in the path, a value built at
// run time, more than one, or a .go file named — and wrongRoot then says nothing.
func manifestNeed(args []string, root []string) (need []string, asked, pass bool) {
	file := ""
	for i, w := range args {
		if strings.HasSuffix(w, ".go") {
			return nil, false, true
		}
		var value string
		switch {
		case w == "-C" || w == "--manifest-path":
			if i+1 >= len(args) {
				return nil, false, true
			}
			value = args[i+1]
		case strings.HasPrefix(w, "--manifest-path="):
			value = strings.TrimPrefix(w, "--manifest-path=")
		case len(w) > 2 && strings.HasPrefix(w, "-C"):
			value = strings.TrimPrefix(w, "-C")
		default:
			continue
		}
		if strings.ContainsAny(value, "$*?") || file != "" || strings.Contains(value, "/") {
			return nil, false, true
		}
		file = value
	}
	if file != "" {
		return []string{file}, true, false
	}
	return root, false, false
}

// wrongRoot reads a `cargo test|check|clippy` or `go test` in a tree with nothing to build where the command points. A
// cargo command that names no manifest, over a tree with one workspace manifest one folder down, has its folder: the job
// runs there. Anything else could only fail and is refused. Its own --manifest-path is read too: `--manifest-path
// Cargo.toml` at a root with no Cargo.toml is the same fault, and says so with the path it named.
func wrongRoot(repo, tip string, command []string) (folder, why string) {
	words := command
	for len(words) > 0 && (words[0] == "env" || strings.Contains(words[0], "=")) {
		words = words[1:]
	}
	fromScript := false
	if script, ok := shellScript(words); ok {
		call, ok := scriptCall(script)
		if !ok {
			return "", ""
		}
		words = call
		fromScript = true
		for len(words) > 0 && (words[0] == "env" || strings.Contains(words[0], "=")) {
			words = words[1:]
		}
	}
	if len(words) < 2 {
		return "", ""
	}
	var root []string
	switch {
	case words[0] == "cargo" && (words[1] == "test" || words[1] == "check" || words[1] == "clippy"):
		root = []string{"Cargo.toml"}
	case words[0] == "go" && words[1] == "test":
		root = []string{"go.mod", "go.work"}
	default:
		return "", ""
	}
	need, asked, pass := manifestNeed(words[2:], root)
	if pass {
		return "", ""
	}
	out, err := exec.Command("git", append([]string{"-C", repo, "ls-tree", "--name-only", "--full-tree", tip, "--"}, need...)...).Output()
	if err != nil || len(out) > 0 {
		return "", ""
	}
	verb := words[0] + " " + words[1]
	if asked {
		if fromScript {
			// A script is never refused: its --manifest-path is the script's own, and moving the job would resolve
			// it against the wrong folder. The call goes out as typed.
			return "", ""
		}
		return "", fmt.Sprintf("fab test: REFUSED, nothing sent: --manifest-path names %s and the tree this job ships has no such file, so `%s` there fails; no job was sent. %s", need[0], verb, readyLine(repo, tip, command))
	}
	several := ""
	if words[0] == "cargo" {
		found := foldersWithManifest(repo, tip)
		if len(found) == 1 {
			return found[0], ""
		}
		if len(found) > 1 {
			several = " More than one folder has one: " + strings.Join(found, "/, ") + "/."
		}
	}
	if fromScript {
		// A script is never refused: no workspace manifest one folder down, or more than one, leaves the call as
		// typed. The row's keep stands for the script form as it does for every call this cannot read.
		return "", ""
	}
	return "", fmt.Sprintf("fab test: the job starts at the checkout's root, which has no %s, so `%s` there fails; no job was sent.%s "+
		"Run tests by name from any folder: fab test NAME|FILE... (or `cd` to it: fab test -- sh -c 'cd DIR && %s')", need[0], verb, several, strings.Join(command, " "))
}

// shellScript is the script of a `sh -c TEXT`, `bash -c TEXT` or `dash -lc TEXT` call: the text after the shell's flag,
// when the command opens with a shell name and a flag that takes a script (-c and its joined forms, -lc, -ec, and the
// rest shellFlag names). ok is false for anything else: a program that is no shell here, a flag that takes a file of
// its own, or too few words.
func shellScript(words []string) (string, bool) {
	if len(words) < 3 || !shellNames.MatchString(path.Base(words[0])) || !shellFlag.MatchString(words[1]) {
		return "", false
	}
	return words[2], true
}

func scriptCall(script string) ([]string, bool) {
	segments, ok := shellSegments(script)
	if !ok || len(segments) != 1 {
		return nil, false
	}
	words := segments[0]
	for len(words) > 0 && (words[0].text == "env" || strings.Contains(words[0].text, "=")) {
		words = words[1:]
	}
	if len(words) < 2 {
		return nil, false
	}
	switch {
	case words[0].text == "cargo" && (words[1].text == "test" || words[1].text == "check" || words[1].text == "clippy"):
	case words[0].text == "go" && words[1].text == "test":
	default:
		return nil, false
	}
	for _, w := range words {
		if strings.Contains(w.text, "$") {
			return nil, false
		}
		if w.text == "cd" || strings.HasPrefix(w.text, "--manifest-path") || w.text == "-C" || strings.HasPrefix(w.text, "-C") && len(w.text) > 2 {
			return nil, false
		}
	}
	out := make([]string, len(words))
	for i, w := range words {
		out[i] = w.text
	}
	return out, true
}

// foldersWithManifest is the folders one level down whose Cargo.toml the command could mean: those that declare a
// workspace, or, when none does, every one that has a Cargo.toml (a lone package is its own workspace).
func foldersWithManifest(repo, tip string) []string {
	list := func(args ...string) (folders []string) {
		out, _ := exec.Command("git", append([]string{"-C", repo}, args...)...).Output()
		for _, line := range strings.Split(string(out), "\n") {
			// git grep names a hit TIP:PATH.
			if folder, file, ok := strings.Cut(strings.TrimPrefix(line, tip+":"), "/"); ok && file == "Cargo.toml" {
				folders = append(folders, folder)
			}
		}
		return folders
	}
	if workspaces := list("grep", "--full-name", "-l", "-E", `^\[workspace[].]`, tip, "--", ":(top,glob)*/Cargo.toml"); len(workspaces) > 0 {
		return workspaces
	}
	return list("ls-tree", "-r", "--name-only", "--full-tree", tip)
}

// askedWhole carries the caller's own FAB_WHOLE=1 into a cargo command: fabd reads that word in the command (reds_first.rs
// WHOLE), and typed before `fab test` it stayed on this machine, so the run came back a part with nothing said.
func askedWhole(command []string) []string {
	const whole = "FAB_WHOLE=1"
	words := strings.Join(command, " ")
	if os.Getenv("FAB_WHOLE") != "1" || !strings.Contains(words, "cargo") || strings.Contains(words, "FAB_WHOLE=") {
		return command
	}
	return append([]string{"env", whole}, command...)
}

// inFolder is command run from folder, spelled as a seat would type it: fabd sizes a job by its script's first program.
func inFolder(folder string, command []string) []string {
	words := make([]string, len(command))
	for i, w := range command {
		words[i] = byname.Quote(w)
	}
	return []string{"sh", "-c", "cd " + byname.Quote(folder) + " && " + strings.Join(words, " ")}
}
