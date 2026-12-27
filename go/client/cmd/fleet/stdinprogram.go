package main


import (
	"fmt"
	"io"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"time"
)

// stdinSettle is how long an open pipe with nothing on it yet is waited for.
const stdinSettle = 2 * time.Second

// stdinProgramRefusal is the refusal for `fab LINE` whose job would have read its program from in, or "".
func stdinProgramRefusal(args []string, in *os.File) string {
	at := slices.Index(args, "--")
	if at < 0 {
		return ""
	}
	// test|build|run is the verb (`fab test`) or the word after it (`fab NODE test`, `fab ci run`).
	head := args[:min(at, 2)]
	if computeAsksHelp(args[:at]) || !slices.ContainsFunc(head, func(w string) bool { return w == "test" || w == "build" || w == "run" }) {
		return ""
	}
	program, flag := stdinReader(args[at+1:])
	if program == "" || !holdsBytes(in) {
		return ""
	}
	return fmt.Sprintf("fab: REFUSED, nothing sent: %s would read its program from standard input, and a job gets none, "+
		"so it would end green having run nothing. Give the program as text (%s %s TEXT), or as a file in a folder "+
		"outside Git: fab test --input FILE -- sh -c '%s \"$FAB_INPUT_DIR/NAME\"' (NAME is FILE's last part).", program, program, flag, program)
}

// holdsBytes says in is a pipe, socket or file with at least one byte to read. A terminal or /dev/null never is.
func holdsBytes(in *os.File) bool {
	info, err := in.Stat()
	if err != nil || info.Mode()&os.ModeCharDevice != 0 {
		return false
	}
	got := make(chan bool, 1)
	go func() {
		n, _ := io.ReadFull(in, make([]byte, 1))
		got <- n > 0
	}()
	select {
	case some := <-got:
		return some
	case <-time.After(stdinSettle):
		return false
	}
}

// stdinReader is the interpreter in command that takes its program from standard input, with its flag for a program
// given as text; "" for every other command.
func stdinReader(command []string) (string, string) {
	command = unwrapped(command)
	if len(command) == 0 {
		return "", ""
	}
	name, rest := filepath.Base(command[0]), command[1:]
	switch {
	case slices.Contains([]string{"sh", "bash", "dash", "zsh", "ksh"}, name):
		if shellReadsStdin(rest) {
			return name, "-c"
		}
	case name == "python" || strings.HasPrefix(name, "python2") || strings.HasPrefix(name, "python3"):
		if scriptReadsStdin(rest, "cmVh", "WX", "") {
			return name, "-c"
		}
	case name == "node" || name == "nodejs":
		if scriptReadsStdin(rest, "epchv", "r", "") {
			return name, "-e"
		}
	case name == "perl":
		if scriptReadsStdin(rest, "eEhv", "", "IMmxFi0Cld") {
			return name, "-e"
		}
	case name == "ruby":
		if scriptReadsStdin(rest, "ehv", "Ir", "0CEKWFix") {
			return name, "-e"
		}
	}
	return "", ""
}

// unwrapped drops the leading words that only run another command: env and its VAR=x words, timeout, nice, nohup,
// setsid, stdbuf.
func unwrapped(command []string) []string {
	takesValue := map[string][]string{
		"env": {"-u", "--unset", "-C", "--chdir"}, "timeout": {"-s", "--signal", "-k", "--kill-after"},
		"nice": {"-n", "--adjustment"}, "stdbuf": {"-i", "-o", "-e"}, "nohup": nil, "setsid": nil,
	}
	for len(command) > 0 {
		wrapper := filepath.Base(command[0])
		valued, ok := takesValue[wrapper]
		if !ok {
			return command
		}
		command = command[1:]
		for len(command) > 0 {
			word := command[0]
			if strings.HasPrefix(word, "-") && word != "-" {
				command = command[1:]
				if slices.Contains(valued, word) && len(command) > 0 {
					command = command[1:]
				}
			} else if wrapper == "env" && (word == "-" || strings.Contains(word, "=")) {
				command = command[1:]
			} else {
				break
			}
		}
		if wrapper == "timeout" && len(command) > 0 {
			command = command[1:] // the duration
		}
	}
	return command
}

// shellReadsStdin: no -c, and either -s, a lone "-", or no script named.
func shellReadsStdin(args []string) bool {
	fromStdin := false
	for i := 0; i < len(args); i++ {
		word := args[i]
		switch {
		case word == "-" || word == "--":
			return fromStdin || i+1 == len(args)
		case word == "--version" || word == "--help":
			return false
		case word == "--rcfile" || word == "--init-file":
			i++
		case strings.HasPrefix(word, "--"):
		case len(word) > 1 && (word[0] == '-' || word[0] == '+'):
			if word[0] == '-' && strings.Contains(word, "c") {
				return false
			}
			fromStdin = fromStdin || word[0] == '-' && strings.Contains(word, "s")
			if last := word[len(word)-1]; last == 'o' || last == 'O' {
				i++
			}
		default:
			return fromStdin
		}
	}
	return true
}

// scriptReadsStdin: a lone "-", or no script and no flag that gives the program or only asks a question (ends). A flag
// in valued takes the next word when nothing follows it in its own; one in joined takes the rest of its word.
func scriptReadsStdin(args []string, ends, valued, joined string) bool {
	for i := 0; i < len(args); i++ {
		word := args[i]
		switch {
		case word == "-":
			return true
		case word == "--":
			return i+1 == len(args) || args[i+1] == "-"
		case word == "--version" || word == "--help" || word == "--eval" || word == "--print" || word == "--check":
			return false
		case word == "--require":
			i++
		case strings.HasPrefix(word, "--"):
			if strings.HasPrefix(word, "--eval=") || strings.HasPrefix(word, "--print=") {
				return false
			}
		case len(word) > 1 && word[0] == '-':
			for at := 1; at < len(word); at++ {
				flag := word[at : at+1]
				if strings.Contains(ends, flag) {
					return false
				}
				if strings.Contains(valued, flag) {
					if at+1 == len(word) {
						i++
					}
					break
				}
				if strings.Contains(joined, flag) {
					break
				}
			}
		default:
			return false
		}
	}
	return true
}
