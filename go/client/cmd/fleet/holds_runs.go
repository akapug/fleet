package main

import (
	"regexp"
	"strings"
)

// The "runs" test of a published hold: whether a shell line runs one of the named commands. It reads literal words. Quoted
// text and a here-document are text, not a command, unless a shell is handed them (bash -c, eval, ssh); $( ) and backquotes
// run. A command reached through a variable, an alias or a script file is not seen.

// runsDepth is how many levels of handed-over text are read: bash -c "ssh h 'git push'" is two.
const runsDepth = 8

// Only a whole, standalone output command with single-quoted data. Check the
// original line: shellRuns strips quotes and splits away pipes and redirects.
var literalOutput = regexp.MustCompile(`^[ \t]*(?:echo|printf[ \t]+'%s(?:\\n)?')(?:[ \t]+'[^'\r\n]*')+[ \t]*$`)

var (
	hereDoc   = regexp.MustCompile(`(?:^|[^<])<<-?[ \t]*\\?["']?([A-Za-z_][A-Za-z0-9_]*)`)
	namesSh   = regexp.MustCompile(`(?:^|[\s;|&(/])(?:bash|sh|zsh|dash|ssh)(?:$|[\s;|&<)])`)
	shCommand = regexp.MustCompile(`^-[a-zA-Z]*c$`)
)

func runsAny(line string, commands [][]string, depth int) bool {
	// Handed-over text may be only part of the command its recipient runs.
	output := depth == runsDepth && literalOutput.MatchString(line)
	runs, inner := shellRuns(dropHereDocs(line))
	for _, run := range runs {
		for i, word := range run {
			for _, command := range commands {
				if runsAt(run[i:], command) {
					return true
				}
			}
			if output {
				break // Match the output command itself, not its data.
			}
			if handsOver(word, run[i+1:]) {
				for _, text := range run[i+1:] {
					if strings.ContainsAny(text, " \t\n;&|") {
						inner = append(inner, text)
					}
				}
			}
		}
	}
	for _, text := range inner {
		if depth > 0 && runsAny(text, commands, depth-1) {
			return true
		}
	}
	return false
}

// handsOver is whether program runs a text among its arguments as a command line.
func handsOver(program string, args []string) bool {
	switch program[strings.LastIndexByte(program, '/')+1:] {
	case "eval", "ssh":
		return true
	case "bash", "sh", "zsh", "dash":
		for _, arg := range args {
			if shCommand.MatchString(arg) {
				return true
			}
		}
	}
	return false
}

// runsAt is whether words starts with command: its program by name or by path, then its other words, with only options
// between them, each with at most one value (git -C DIR push; not git stash push). A git push whose repository is written
// as a path stays on this computer and is not one; a remote's name does not say where it leads.
func runsAt(words, command []string) bool {
	if words[0][strings.LastIndexByte(words[0], '/')+1:] != command[0] {
		return false
	}
	i := 1
	for _, want := range command[1:] {
		for i < len(words) && words[i] != want {
			if !strings.HasPrefix(words[i], "-") {
				return false
			}
			i++
			if i < len(words) && words[i] != want && !strings.HasPrefix(words[i], "-") {
				i++
			}
		}
		if i >= len(words) {
			return false
		}
		i++
	}
	if len(command) == 2 && command[0] == "git" && command[1] == "push" {
		for ; i < len(words); i++ {
			switch word := words[i]; {
			case word == "-o" || word == "--push-option":
				i++
			case !strings.HasPrefix(word, "-"):
				return !(strings.HasPrefix(word, "/") || strings.HasPrefix(word, "./") || strings.HasPrefix(word, "../") ||
					strings.HasPrefix(word, "file://"))
			}
		}
	}
	return true
}

// dropHereDocs takes out each here-document no shell reads: a commit message or a file's text. One whose end word is not
// found is kept.
func dropHereDocs(line string) string {
	lines := strings.Split(line, "\n")
	kept := make([]string, 0, len(lines))
	for i := 0; i < len(lines); i++ {
		kept = append(kept, lines[i])
		m := hereDoc.FindStringSubmatch(lines[i])
		if m == nil || namesSh.MatchString(lines[i]) {
			continue
		}
		for end := i + 1; end < len(lines); end++ {
			if strings.TrimSpace(lines[end]) == m[1] {
				i = end
				break
			}
		}
	}
	return strings.Join(kept, "\n")
}

// shellRuns splits a shell line into its commands' words, quotes and backslashes taken off, and returns apart what each
// $( ) and backquote runs. One left open runs to the end of the line.
func shellRuns(line string) (runs [][]string, inner []string) {
	var run []string
	var word strings.Builder
	open := false
	endWord := func() {
		if open && word.Len() > 0 {
			run = append(run, word.String())
		}
		word.Reset()
		open = false
	}
	endRun := func() {
		endWord()
		if len(run) > 0 {
			runs = append(runs, run)
		}
		run = nil
	}
	add := func(text string) {
		word.WriteString(text)
		open = true
	}
	// substitution reads the $( ) or backquote that starts at i and returns where it ends.
	substitution := func(i int) int {
		if line[i] == '`' {
			end := closing(line, i+1, '`')
			inner = append(inner, line[i+1:end])
			return end
		}
		depth, j := 1, i+2
		for ; j < len(line); j++ {
			switch line[j] {
			case '\\':
				j++
			case '\'', '"':
				j = closing(line, j+1, line[j])
			case '(':
				depth++
			case ')':
				depth--
			}
			if depth == 0 {
				break
			}
		}
		inner = append(inner, line[i+2:min(j, len(line))])
		return j
	}
	substitutes := func(i int) bool {
		return line[i] == '`' || line[i] == '$' && i+1 < len(line) && line[i+1] == '('
	}
	for i := 0; i < len(line); i++ {
		switch c := line[i]; {
		case c == '\\' && i+1 < len(line):
			i++
			if line[i] != '\n' {
				add(line[i : i+1])
			}
		case c == '\'':
			end := closing(line, i+1, '\'')
			add(line[i+1 : end])
			i = end
		case c == '"':
			add("")
			for i++; i < len(line) && line[i] != '"'; i++ {
				if line[i] == '\\' && i+1 < len(line) && strings.IndexByte("\\\"$`\n", line[i+1]) >= 0 {
					i++
					if line[i] != '\n' {
						add(line[i : i+1])
					}
				} else if substitutes(i) {
					i = substitution(i)
				} else {
					add(line[i : i+1])
				}
			}
		case substitutes(i):
			add("$()")
			i = substitution(i)
		case c == '#' && !open:
			for i+1 < len(line) && line[i+1] != '\n' {
				i++
			}
		case c == ' ' || c == '\t' || c == '\r':
			endWord()
		case strings.IndexByte("\n;|&()<>", c) >= 0:
			endRun()
		default:
			add(line[i : i+1])
		}
	}
	endRun()
	return runs, inner
}

// closing is the index of the quote that ends the text starting at from, or the line's length.
func closing(line string, from int, quote byte) int {
	for i := from; i < len(line); i++ {
		if line[i] == '\\' && quote != '\'' {
			i++
		} else if line[i] == quote {
			return i
		}
	}
	return len(line)
}
