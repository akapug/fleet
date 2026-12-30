package main

import (
	"bufio"
	"fmt"
	"io"
	"os"
	"strings"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/terminal"
)

// landQuestion is what `fleet land yes` asks a person, and the code by which the front knows the answer (fleetd-gates
// land/yes.rs).
type landQuestion struct {
	Code string `json:"code"`
	Text string `json:"text"`
}

// landShellIsNoPersons is the fact that says nobody sits at this process, or "" (ownerkey.go).
func landShellIsNoPersons() string {
	global, err := envhome.GlobalDir()
	if err != nil {
		return "its fleet home is not known"
	}
	raw, _ := os.ReadFile(selfCgroup)
	out, err := os.Stdout.Stat()
	return notAPersons(string(raw), global, os.Getenv, terminal.Person() && err == nil && out.Mode()&os.ModeCharDevice != 0)
}

// landAsk shows the question and takes the yes; anything else is why there is none.
func landAsk(q landQuestion, noPerson string, in io.Reader, out io.Writer) string {
	if noPerson != "" {
		return "refused: a person says this yes, in their own terminal, and here " + noPerson + ". Next: a person types the same words in theirs"
	}
	fmt.Fprintf(out, "%s\nType yes to let it go in, anything else to leave it out: ", q.Text)
	said, _ := bufio.NewReader(in).ReadString('\n')
	if !strings.EqualFold(strings.TrimSpace(said), "yes") {
		return "no yes was said: it stays out"
	}
	return ""
}
