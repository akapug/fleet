package main

import (
	"regexp"
	"slices"
	"strings"
)

// moduleWord is a dotted module or test id: the words a `-m tests` module list carries.
var moduleWord = regexp.MustCompile(`^[A-Za-z_]\w*(\.[A-Za-z_]\w*)*$`)

func foldModules(command []string, bound int) []string {
	if len(command) <= bound || len(command) < 3 || command[1] != "-m" || command[2] != "tests" {
		return command
	}
	names := command[3:]
	if !slices.ContainsFunc(names, func(name string) bool { return !moduleWord.MatchString(name) }) {
		return append(slices.Clone(command[:3]), "--modules", strings.Join(names, " "))
	}
	return command
}
