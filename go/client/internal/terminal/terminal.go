// Package terminal says whether a person sits at stdin, and puts one question to them. Nobody there is no yes: the caller says which flag stands for it.
package terminal

import (
	"bufio"
	"fmt"
	"os"
	"strings"
)

// Person: stdin is a terminal, and not the /dev/null an agent's harness hands a command.
func Person() bool { return atTerminal(os.Stdin) }

// CanAsk requires the plan on stdout and the question on stderr to be visible too.
func CanAsk() bool { return Person() && atTerminal(os.Stdout) && atTerminal(os.Stderr) }

func atTerminal(f *os.File) bool {
	st, err := f.Stat()
	if err != nil || st.Mode()&os.ModeCharDevice == 0 {
		return false
	}
	null, err := os.Stat(os.DevNull)
	return err != nil || !os.SameFile(st, null)
}

// Yes asks on stderr and reads one line. Only y or yes is one.
func Yes(question string) bool {
	fmt.Fprint(os.Stderr, question+" [y/N] ")
	line, _ := bufio.NewReader(os.Stdin).ReadString('\n')
	line = strings.ToLower(strings.TrimSpace(line))
	return line == "y" || line == "yes"
}
