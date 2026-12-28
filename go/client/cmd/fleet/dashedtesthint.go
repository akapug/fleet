package main

import (
	"fmt"
	"os"
	"os/exec"
	"regexp"
	"slices"
	"strings"
)

var testWord = regexp.MustCompile(`^[A-Za-z_][A-Za-z0-9_]{5,}$`)

// dashedTestHint is one line for `fab test --patch F -- NAME`, which runs NAME as a program and ends 127 on the node:
// the one word after -- is no program here and the checkout has a test of that name. The job is sent as it stands.
func dashedTestHint(args []string, dir string) string {
	at := slices.Index(args, "--")
	if at < 0 || at != len(args)-2 || !slices.Contains(args[:at], "test") || !testWord.MatchString(args[at+1]) {
		return ""
	}
	name := args[at+1]
	if _, err := exec.LookPath(name); err == nil {
		return ""
	}
	if _, err := os.Stat(name); err == nil {
		return ""
	}
	if exec.Command("git", "-C", dir, "grep", "-qE", "(fn|func|def) "+name+"[^A-Za-z0-9_]").Run() != nil {
		return ""
	}
	return fmt.Sprintf("fab: %s is a test, and behind -- it runs as a program; name it without the dashes: fab %s", name, strings.Join(slices.Delete(slices.Clone(args), at, at+1), " "))
}
