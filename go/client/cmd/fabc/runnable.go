package main


import (
	"fmt"
	"os"
	"os/exec"
	"strings"
)

// byName is the ready line for every case here: `fab test NAME` finds the test in the tree it ships and builds the
// command for its crate, package or folder (byname.go), so no flag and no folder is typed by hand.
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

// readyLine is the one line to type instead: the command's own name when it holds one, NAME when it holds none.
func readyLine(command []string) string {
	if name := testName(command); name != "" {
		return "Name the test instead: fab test " + name
	}
	return byName
}

// unrunnable is the refusal for a job command whose first word cannot run, or "".
func unrunnable(repo, tip string, command []string) string {
	if len(command) == 0 {
		return ""
	}
	first := command[0]
	if strings.HasPrefix(first, "-") {
		return fmt.Sprintf("fab test: REFUSED, nothing sent: the first word after --, %q, is a flag, not a program, so the node could only answer command not found. %s", first, readyLine(command))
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
	// Not on this PATH: is it a file in the tree the job ships?
	out, err := exec.Command("git", "-C", repo, "ls-tree", "--name-only", "--full-tree", tip, "--", first).Output()
	if err != nil || len(out) > 0 {
		return ""
	}
	return fmt.Sprintf("fab test: REFUSED, nothing sent: %q is no program on PATH and no file in the tree this job ships, so the node could only answer command not found. %s", first, readyLine(command))
}
