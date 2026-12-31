package main

// The words cmdTest's own parser does not own, handed to the one client that does: the package this program links,
// cmd/fabclient, reached through fabclient.Run.
//
// currentcompute.go held the other half of this rule (currentComputeFlagsMatch, for `fab test|build|run`), and deleted with
// it. The half that stayed here is the one verb's help: `fab log|logs|tail JOB --follow` and `fab job log JOB --follow`
// are routes to one held read a job, so their help is served by the route, never by this parser.

import (
	"slices"
	"strings"

	"github.com/akapug/fleet/client/cmd/fabclient"
)

// keptOr runs this parser's own verb, unless the line carries a word the one client it links serves: then the package
// takes the whole line. keptHandedOn is what that package answers when the line carries none of keptComputeWords, which
// cannot happen once keptCall has said yes — the sentinel keeps the two halves honest: a call this parser owns never
// reaches the package, and one the package owns never comes back as "not mine".
const keptHandedOn = -1

// keptOr is the verbs table's arm for `fab test|build|run`: this parser first, the linked client for a word it does
// not own. own is cmdTest, which takes the kind its verb names.
func keptOr(own func([]string, string) int, verb string, argv []string, kind string) int {
	if !keptHandsOff(verb, argv) {
		return own(argv, kind)
	}
	return fabclient.Run(append([]string{defaultKindVerb(kind)}, argv...))
}

// keptComputeWords is the whole of what the kept client serves that cmdTest's own parser does not. `--isolated-network`
// is not here: cmdTest serves it itself (its --isolated-network arm), and `--artifact`, `--input` and
// `--isolated-toolchain` are served here too.
var keptComputeWords = []string{
	"--patch", "--again", "--steps", "--only", "--state", "--hub-port", "--work-kind", "--min-core-speed", "--input-follow-outside",
	"--repo-id", "--snapshot", "--no-snapshot", "--isolated-limits", "--isolated-sockets",
	"--fab-source", "--fab-source-repo", "--fab-source-commit", "--fab-source-tree",
	"--gate-authority", "--gate-request-key", "--gate-expected-tree", "--gate-identity-json",
	"--gate-queue-s", "--gate-execution-s", "--gate-label", "--gate-class",
}

// defaultKindVerb names the verb this cmdTest call is: cmdTest serves test, build and run, and the kept client's own
// grammar takes them the same way (cmd/fabclient's run() dispatches test, build and run alike).
func defaultKindVerb(defaultKind string) string {
	switch defaultKind {
	case "CARGO_BUILD":
		return "build"
	case "BUILD":
		return "run"
	default:
		return "test"
	}
}

// keptCall reports whether a `fab test|build|run` line carries a word the one client it links serves, flags before any
// "--" only: everything past "--" is the job's own command and is never parsed here (cmdTest's own rule).
func keptCall(verb string, argv []string) bool {
	flags := argv
	if at := slices.Index(argv, "--"); at >= 0 {
		flags = argv[:at]
	}
	for _, word := range flags {
		name, _, _ := strings.Cut(word, "=")
		if slices.Contains(keptComputeWords, name) {
			return true
		}
	}
	return false
}

// keptHandsOff reports whether `fab VERB LINE` runs in the package this program links rather than in this parser: a
// compute call carrying a word cmdTest does not own, or a job's follow whose read the routes hold. A help ask is never
// handed on: the page a reader came for is this parser's own (the rule computeCompiled in currentcompute.go held).
func keptHandsOff(verb string, rest []string) bool {
	switch verb {
	case "test", "build", "run":
		return !asksHelp(rest) && keptCall(verb, rest)
	case "log", "logs", "tail":
		return carriesFollow(rest)
	}
	return false
}

// logFollowFlags are the words that make a job's log a follow, which reads to the job's end (the routes hold it).
var logFollowFlags = []string{"-f", "--follow"}

// carriesFollow says whether a job's log line follows it to the end: it names a job and carries no option but a follow
// takes. With -n it prints the last lines and ends, so it is not a follow.
func carriesFollow(args []string) bool {
	job := false
	for i := 0; i < len(args); i++ {
		switch arg := args[i]; {
		case slices.Contains(logFollowFlags, arg):
		case arg == "--project" || arg == "--client-root":
			i++
		case strings.HasPrefix(arg, "-"):
			return false
		default:
			job = true
		}
	}
	return job
}
