package main


import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"syscall"
)

// routeExec replaces this process with a release binary; a test stands in for it.
var routeExec = syscall.Exec

// serveCiTrunk answers fab ci trunk with this release's fleetd keeper pass, which reads FLEET_HOME and FAB_HOME as the
// keeper timers do.
func serveCiTrunk(args []string, call routeCall) routeOutcome {
	fleetd := filepath.Join(call.release, "bin", "fleetd")
	if info, err := os.Stat(fleetd); err != nil || !info.Mode().IsRegular() || info.Mode().Perm()&0o111 == 0 {
		fmt.Fprintf(os.Stderr, "fab ci trunk: this release ships no executable %s, the trunk keeper's pass; nothing was judged\n", fleetd)
		return routeOutcome{served: true, exit: 2}
	}
	err := routeExec(fleetd, append([]string{fleetd, "tick", "ci_trunk"}, args...), os.Environ())
	fmt.Fprintf(os.Stderr, "fab ci trunk: cannot exec %s: %v\n", fleetd, err)
	return routeOutcome{served: true, exit: 2}
}

// serveFabLand: fabd's land forms are the fab client's; every other one is fleet land's.
func serveFabLand(args []string, call routeCall) routeOutcome {
	if landFabd(args, os.Getenv) {
		execFabc(call.release, args, []string{"land"})
		return routeOutcome{served: true, exit: 2}
	}
	return serveLandService(args, call)
}

func landNotServed(args []string, call routeCall) routeOutcome {
	fmt.Fprintf(os.Stderr, "%s %s: REFUSED, nothing ran: this land form is not served here. "+
		"Served: %s [--apply] [--repo DIR] and its check, revert, withdraw, batch and on-main (the land service); "+
		"report and trains (read here); --fix, --via-fabd, --json and --past-jam on a land are not supported: a cure lands as an "+
		"ordinary lane (scripts/land). Usage: %s --help\n", call.verb, strings.Join(args, " "), call.verb, call.verb)
	return routeOutcome{served: true, exit: landUsageRC}
}

const trainUsage = "usage: fab train land [fleet land's words]   (the land service, as fleet land)\n" +
	"fab train read and fab train status are not served: no read gates a land, and fleet keeps no land read ledger. " +
	"Ask for and answer a read in the pair's meld room " +
	"(fleet chat meld); read a lane's lands with fleet land report."

// serveTrain answers fab train: land is fleet land's; every other word refuses by name.
func serveTrain(args []string, call routeCall) routeOutcome {
	if len(args) == 0 || landHelpWord(args) {
		fmt.Println(trainUsage)
		return routeOutcome{served: true, exit: 0}
	}
	if args[0] == "land" {
		call.verb = "fleet land"
		return serveLandService(args[1:], call)
	}
	fmt.Fprintf(os.Stderr, "fab train %s: REFUSED, nothing recorded: %s\n", args[0], trainUsage)
	return routeOutcome{served: true, exit: 2}
}

// testSplitRetired is the successor fab test split names: its leading words are fab test, a verb this client serves, so a
// routes.json retired row would never reach the call; it is retired here, by the same line a retired row answers.
const testSplitRetired = "fab test split is retired; split a slow Rust test " +
	"file into tests/*.rs modules by hand, and run a crate's tests in parallel with scripts/cargo-test-par"

// serveTestSplit answers fab test split as retired: exit 2, or 0 with the line on stdout when help was asked for.
func serveTestSplit(args []string, call routeCall) routeOutcome {
	line := retiredAnswer(call.verb, testSplitRetired)
	if asksHelp(args) {
		fmt.Println(line)
		return routeOutcome{served: true, exit: 0}
	}
	fmt.Fprintln(os.Stderr, line)
	return routeOutcome{served: true, exit: exitRetired}
}

// fireNotServed is the answer for every fleet fire word but list.
func fireNotServed(args []string) routeOutcome {
	word := "(no word)"
	if len(args) > 0 {
		word = args[0]
	}
	fmt.Fprintf(os.Stderr, "fleet fire %s: REFUSED, nothing ran: fleet serves only fleet fire list. "+
		"Other fleet fire subcommands are not served here\n", word)
	return routeOutcome{served: true, exit: 2}
}
