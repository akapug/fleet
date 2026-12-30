package main

import (
	"regexp"
	"slices"
	"strings"
)

// The same dispatch-derived subjects serve the build cache and the inert walk.
// Alternatives in `get|wait|log` are separate subverbs, not just the first word.
func helpSubjects(name, page string) []string {
	subjects := []string{name}
	pattern := regexp.MustCompile(`(?m)^(?:usage: |[ \t]+)fab ` + regexp.QuoteMeta(name) + ` ([a-z][a-z-]*(?:\|[a-z][a-z-]*)*)\b`)
	for _, match := range pattern.FindAllStringSubmatch(page, -1) {
		for _, sub := range strings.Split(match[1], "|") {
			subjects = append(subjects, name+" "+sub)
		}
	}
	// Read usage also writes `show ID | list ...` and an indented `report`
	// continuation. Ask the read owner's existing predicate, not another verb
	// list, before deriving these pages; its full scope/refusal text must win
	// over a broader resident usage for the same registered leaf.
	for _, line := range strings.Split(page, "\n") {
		for _, alternative := range strings.Split(line, " | ") {
			words := strings.Fields(alternative)
			if len(words) > 0 && supportedReadVerb(name, words[0]) {
				subjects = append(subjects, name+" "+words[0])
			}
		}
	}
	slices.Sort(subjects)
	return slices.Compact(subjects)
}

func parserHelpPages() map[string]string {
	pages := map[string]string{}
	for name, verb := range verbs {
		if verb.help == nil {
			continue
		}
		page, _ := verb.help([]string{"--help"})
		for _, subject := range helpSubjects(name, page) {
			args := append(strings.Fields(strings.TrimPrefix(subject, name)), "--help")
			if answer, ok := verb.help(args); ok {
				pages["fab "+subject] = answer
			}
		}
	}
	return pages
}

// These verbs used to answer every help ask with the entire root page. The
// existing root usage already owns their grammar; select its own line and any
// continuation instead of keeping a second list of command spellings.
func scopedSharedHelp(name string) string {
	if name == "sleep" || name == "down" || name == "up" {
		// One flag per verb, as cmdPower's own refusal names it (power.go): sleep takes --id B, down --no-poweroff.
		accepts := "down also accepts --no-poweroff"
		if name == "sleep" {
			accepts = "sleep also accepts --id B, your own whole booking to sleep it inside"
		}
		return "usage: fab " + name + " HOST (" + accepts + "; drain/kill/firmware flags are not served here)\n"
	}
	// want and wake begin with their own call: the shared `fab maint|node|book|...|want NODE`
	// line is a call that does not work for them (want takes LABEL CORES, wake HOST), so it is
	// left out of their pages. maint, book, gc and the rest keep it as they are.
	sharedLineCallDoesNotWork := name == "want" || name == "wake"
	var lines []string
	keeping := false
	for _, line := range strings.Split(helpText, "\n") {
		trimmed := strings.TrimSpace(line)
		if strings.HasPrefix(trimmed, "fab ") {
			fields := strings.Fields(trimmed)
			keeping = slices.Contains(strings.Split(fields[1], "|"), name)
			if keeping && sharedLineCallDoesNotWork && strings.Contains(fields[1], "|") {
				keeping = false
				continue
			}
		} else if !strings.HasPrefix(line, " ") {
			keeping = false
		}
		if keeping {
			lines = append(lines, trimmed)
		}
	}
	if len(lines) == 0 {
		return "usage: fab " + name + " [args]\n"
	}
	page := "usage: " + strings.Join(lines, "\n       ") + "\n"
	if name == "want" {
		page += "\nexample: fab want my-build 32\n"
	}
	if name == "wake" {
		page += "\nexample: fab wake HOST\n"
	}
	if name == "jest" || name == "vitest" || name == "js" {
		page += "\n" + jobTree + "\n" + jobFlags
	}
	return page
}
