// land is the standalone native landing front. The sibling fabc-client owns
// the parser, authenticated fabd calls and job exit codes; exec keeps that one
// implementation without consulting PATH, route aliases or an old runtime.
package main

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"syscall"
)

const help = `land is fab land: the same verb, options and exit codes. fab land is its one spelling, the one
the guide, a sealed review's next step and fab --help use, so this help and every remedy print that.

usage: fab land (--tip SHA | --ref REF) [options]
       fab land --branches [--repo DIR]
       fab land log [--since EPOCH] [--limit N] [--json]

Submit a landing job or read its ledger through the existing native fabd client:
  --repo DIR --lane-ref REF --env NAME --modules M,M --key K
  --host H --role R --detach --json --quiet
  --dry-run  Preview the configured forge, branch and range, and whether the agreement the land
             checks is present or missing; never upload or queue. Needs history fabd already holds.
  --client-root DIR --project P --fabd-repo R

Basic landing only. Tasks, lanes, review/read, mr and releases are not standalone
land subcommands here. No old-runtime fallback.
`

// asksHelp: `--help` or `-h` before any `--`, or `help` first. Help is decided here, before fabc-client is reached, so
// `land log --help` or `land --tip SHA --help` prints this page and never reads the ledger or submits a land.
func asksHelp(argv []string) bool {
	for _, arg := range argv {
		if arg == "--" {
			return false
		}
		if arg == "--help" || arg == "-h" {
			return true
		}
	}
	return len(argv) > 0 && argv[0] == "help"
}

func command(argv []string) ([]string, int) {
	if asksHelp(argv) {
		fmt.Print(help)
		return nil, 0
	}
	if len(argv) == 0 {
		fmt.Fprint(os.Stderr, help)
		return nil, 1
	}
	if argv[0] != "log" && !strings.HasPrefix(argv[0], "-") {
		fmt.Fprintf(os.Stderr, "land: subcommand %q is not available; use fab land --tip SHA, fab land --ref REF or fab land log\n", argv[0])
		return nil, 1
	}
	// fabc's remedies say `fab land` whichever front ran it: the land command's one spelling.
	return append([]string{"land", "land"}, argv...), 0
}

func main() {
	argv, code := command(os.Args[1:])
	if argv == nil {
		os.Exit(code)
	}
	self, err := os.Executable()
	if err == nil {
		self, err = filepath.EvalSymlinks(self)
	}
	if err == nil {
		binary := filepath.Join(filepath.Dir(self), "fabc-client")
		err = syscall.Exec(binary, argv, os.Environ())
	}
	fmt.Fprintf(os.Stderr, "land: cannot execute sibling native fabc-client: %v (no fallback)\n", err)
	os.Exit(2)
}
