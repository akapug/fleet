package main

import (
	"regexp/syntax"
	"strings"
	"unicode"
)

// requiredLiterals is a set of texts of which every match of expr holds at least one, or nil when it cannot name
// one. A line that holds none cannot match, so it needs no regexp run: the reserved patterns start with \b or \s*,
// which keeps the regexp package from skipping ahead by itself, and a wide lane paid 40 s for it. The push scan
// ships with this file (export/manifest.json).
func requiredLiterals(expr string) []string {
	re, err := syntax.Parse(expr, syntax.Perl)
	if err != nil {
		return nil
	}
	return literalsOf(re)
}

func literalsOf(re *syntax.Regexp) []string {
	switch re.Op {
	case syntax.OpLiteral:
		// Under (?i) only the runes with one case are sure; the longest run of them stands for the text.
		best, run := "", ""
		for _, r := range re.Rune {
			if r == unicode.ReplacementChar || (re.Flags&syntax.FoldCase != 0 && unicode.SimpleFold(r) != r) {
				run = ""
				continue
			}
			if run += string(r); len(run) > len(best) {
				best = run
			}
		}
		if best != "" {
			return []string{best}
		}
	case syntax.OpCapture, syntax.OpPlus:
		return literalsOf(re.Sub[0])
	case syntax.OpRepeat:
		if re.Min > 0 {
			return literalsOf(re.Sub[0])
		}
	case syntax.OpConcat:
		// Each part must match, so any part's set will do: the one whose shortest text is longest skips the most lines.
		var best []string
		for _, sub := range re.Sub {
			if lits := literalsOf(sub); shortest(lits) > shortest(best) {
				best = lits
			}
		}
		return best
	case syntax.OpAlternate:
		var all []string
		for _, sub := range re.Sub {
			lits := literalsOf(sub)
			if lits == nil {
				return nil
			}
			all = append(all, lits...)
		}
		return all
	}
	return nil
}

func shortest(lits []string) int {
	n := 0
	for i, lit := range lits {
		if i == 0 || len(lit) < n {
			n = len(lit)
		}
	}
	return n
}

// mayMatch is false only when text holds none of lits, so the expression they came from cannot match it.
func mayMatch(lits []string, text string) bool {
	for _, lit := range lits {
		if strings.Contains(text, lit) {
			return true
		}
	}
	return lits == nil
}
