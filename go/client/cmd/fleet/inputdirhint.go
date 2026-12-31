package main

import (
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
)

func inputDirRefusal(args []string) string {
	at := slices.Index(args, "--")
	if at < 0 {
		return ""
	}
	cmd := args[at+1:]
	program, start := programWord(cmd)
	if program == "" || isShellProgram(program) || start < 0 {
		return ""
	}
	input := ""
	for i, word := range args[:at] {
		if value, ok := strings.CutPrefix(word, "--input="); ok {
			input = value
		} else if word == "--input" && i+1 < at {
			input = args[i+1]
		}
	}
	shape := bashForm(cmd, start)
	if input != "" {
		return fmt.Sprintf("fab: REFUSED, nothing sent: %s is no shell, so no shell runs on the box here and "+
			"$FAB_INPUT_DIR stays as it stands in the job's words: fab test --input %s -- %s", program, input, shape)
	}
	return fmt.Sprintf("fab: REFUSED, nothing sent: %s is no shell, so no shell runs on the box here and "+
		"$FAB_INPUT_DIR stays as it stands in the job's words: fab test -- %s", program, shape)
}

// programWord names the program of the command: the first word, or the first word after the wrappers and assignments a
// command may open with (`env VAR=x python3 ...`, `sudo -u root bash ...`). A flag of a wrapper is read past with its
// value (`sudo -u root`), so the shell behind it is the program and not the flag. A command that opens with nothing but
// those has no program. The second result is where bash -c must start, or -1 without a variable.
// A flag and its value must stay with their wrapper. Record that boundary while consuming the flag:
// a backward search could mistake a value like the `nice` in `env -u nice -C $FAB_INPUT_DIR` for a wrapper.
func programWord(cmd []string) (string, int) {
	start := slices.IndexFunc(cmd, func(word string) bool {
		return strings.Contains(word, "$FAB_INPUT_DIR") || strings.Contains(word, "${FAB_INPUT_DIR}")
	})
	for i := 0; i < len(cmd); {
		word := cmd[i]
		valued, ok := commandWrappers[filepath.Base(word)]
		if !ok {
			if strings.Contains(word, "=") {
				i++
				continue
			}
			return filepath.Base(word), min(i, start)
		}
		owner, wrapper := i, filepath.Base(word)
		for i++; i < len(cmd); {
			word := cmd[i]
			if !strings.HasPrefix(word, "-") || word == "-" {
				if wrapper == "env" && (word == "-" || strings.Contains(word, "=")) {
					i++
					continue
				}
				break
			}
			if word == "--" {
				i++
				break
			}
			flag := i
			i++ // includes --flag=value and flags with no value
			if slices.Contains(valued, word) && i < len(cmd) {
				i++
			}
			if flag <= start && start < i {
				start = owner
			}
		}
		if wrapper == "timeout" && i < len(cmd) {
			if start == i {
				start = owner
			}
			i++ // duration, including after --
		}
	}
	return "", -1
}

// commandWrappers are the words a command may open with before the name of its program, and the flags of each that
// carry the word behind them (go/client/cmd/fleet/stdinprogram.go unwrapped). own-kernel takes -n and -r (no value)
// and -- as a separator; in-machine takes the command right behind it.
var commandWrappers = map[string][]string{
	"env": {"-u", "--unset", "-C", "--chdir"}, "timeout": {"-s", "--signal", "-k", "--kill-after"},
	"nice": {"-n", "--adjustment"}, "stdbuf": {"-i", "-o", "-e"},
	"sudo":  {"-u", "--user", "-g", "--group"},
	"nohup": nil, "setsid": nil, "command": nil, "time": nil, "exec": nil, "builtin": nil,
	"own-kernel": nil, "in-machine": nil,
}

// bashForm is the line that works: the caller's own words under bash -c, the script itself in single quotes so nothing
// here is filled in twice, and every $FAB_INPUT_DIR in the words in double quotes so the shell bash -c starts fills it
// in. A word with a space in it is quoted as one word of the script: the piece before the variable and the piece after
// are joined by "$FAB_INPUT_DIR" with no space between them, so the path stays one word. The wrappers stand at the
// front as the caller wrote them; programWord moves the cut earlier for a front word that needs expansion, including its wrapper if needed.
func bashForm(cmd []string, start int) string {
	wrappers := cmd[:start]
	program := cmd[start:]
	words := make([]string, len(program))
	for i, word := range program {
		words[i] = scriptWord(word)
	}
	if len(wrappers) == 0 {
		return "bash -c " + shellQuote(strings.Join(words, " "))
	}
	front := make([]string, len(wrappers))
	for i, word := range wrappers {
		front[i] = shellQuote(word)
	}
	return strings.Join(front, " ") + " bash -c " + shellQuote(strings.Join(words, " "))
}

// scriptWord is one word of the bash -c script: the pieces around $FAB_INPUT_DIR each quoted as a word of a shell
// script, joined by the variable in double quotes. A word with no variable in it is quoted whole. The pieces are joined
// with no space between them, so a path with a space in it stays one word of the script.
func scriptWord(word string) string {
	for _, form := range []string{"${FAB_INPUT_DIR}", "$FAB_INPUT_DIR"} {
		if !strings.Contains(word, form) {
			continue
		}
		var built strings.Builder
		rest := word
		for {
			at := strings.Index(rest, form)
			if at < 0 {
				break
			}
			if piece := rest[:at]; piece != "" {
				built.WriteString(shellQuote(piece))
			}
			built.WriteString(`"` + form + `"`)
			rest = rest[at+len(form):]
		}
		if rest != "" {
			built.WriteString(shellQuote(rest))
		}
		return built.String()
	}
	return shellQuote(word)
}

// shellQuote is one word of a shell script (go/client/internal/fabd/hubports.go): a word with nothing a shell reads
// stands as it is, and any other is in single quotes.
func shellQuote(word string) string {
	if word == "" || shellUnsafe.MatchString(word) {
		return "'" + strings.ReplaceAll(word, "'", `'\''`) + "'"
	}
	return word
}

// shellUnsafe is what a shell reads: any byte outside [\w@%+=:,./-].
var shellUnsafe = regexp.MustCompile(`[^\w@%+=:,./-]`)

// isShellProgram says the word is a shell that would fill $FAB_INPUT_DIR in: sh, bash, dash, ksh or zsh.
func isShellProgram(word string) bool {
	return slices.Contains([]string{"sh", "bash", "dash", "ksh", "zsh"}, filepath.Base(word))
}

// inputDirHint is one line for `fab test --input PATH -- sh -c "python3 $FAB_INPUT_DIR/measure.py"`: in double quotes the
// caller's shell fills the variable in, with nothing or with its own job's folder (here), so the job is sent
// "/measure.py". It speaks only when the word names a file PATH really carries; the job is sent as it stands.
func inputDirHint(args []string, here string) string {
	at := slices.Index(args, "--")
	if at < 0 {
		return ""
	}
	input := ""
	for i, word := range args[:at] {
		if value, ok := strings.CutPrefix(word, "--input="); ok {
			input = value
		} else if word == "--input" && i+1 < at {
			input = args[i+1]
		}
	}
	info, err := os.Stat(input)
	if input == "" || err != nil {
		return ""
	}
	carries := func(path string) bool {
		first, _, _ := strings.Cut(path, "/")
		if first == "" {
			return false
		}
		if !info.IsDir() {
			return first == filepath.Base(input)
		}
		_, err := os.Lstat(filepath.Join(input, first))
		return err == nil
	}
	for _, text := range args[at+1:] {
		// Text that still holds the variable's name was not filled in by the caller's shell: "$FAB_INPUT_DIR"/x.sh.
		if strings.Contains(text, "FAB_INPUT_DIR") {
			continue
		}
		for _, word := range strings.FieldsFunc(text, func(r rune) bool { return strings.ContainsRune(" \t\n\"';|&()<>=", r) }) {
			rest, ok := strings.CutPrefix(word, here+"/")
			if !ok || !carries(rest) {
				continue
			}
			if _, err := os.Lstat(word); here == "" && err == nil {
				continue // a real path of this machine
			}
			return fmt.Sprintf("fab: the command says %s: your shell filled in FAB_INPUT_DIR before the job was sent. Write the variable in single quotes: sh -c '... \"$FAB_INPUT_DIR/%s\"'", word, rest)
		}
	}
	return ""
}
