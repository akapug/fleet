package main

// The owner's queue and the review record: a thin forward to fleetd's owner.run. The words go over the socket as
// typed, the service parses them, and this prints what it answers. Only the verbs that carry a body read stdin.

import (
	"encoding/json"
	"fmt"
	"os"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/sock"
)

const ownerTimeoutMs = 30000

// ownerBodyVerbs always read stdin for their body.
var ownerBodyVerbs = map[string]bool{"fleet decide file": true, "fleet decide revise": true, "fleet asks add": true}

// Dispatch asks prefer inline words; criteria goals carry a body, timed goals do not.
func ownerReadsBody(verb string, args []string) bool {
	if len(args) == 0 {
		return false
	}
	if verb == "fab dispatch" && (args[0] == "send" || args[0] == "add") {
		return dispatchNeedsStdin(args[1:])
	}
	if ownerBodyVerbs[verb+" "+args[0]] {
		return true
	}
	if verb != "fab goal" {
		return false
	}
	if args[0] == "add" {
		for _, arg := range args[1:] {
			if arg == "--words-ref" || strings.HasPrefix(arg, "--words-ref=") {
				return true
			}
		}
	}
	if args[0] == "revise" && len(args) > 1 {
		// A criteria revise takes no word but the id (fleetd/goalcriteria.py FLAGS); any other word (--next, --due, --bar)
		// is a timed revise, which has no body. Reading for one hung seats' `fab goal revise task/N --next ...` in read(0).
		if !strings.Contains(args[1], "/") || strings.HasPrefix(args[1], "goal/") {
			return false
		}
		for _, arg := range args[2:] {
			if arg != "--criteria" {
				return false
			}
		}
		return true
	}
	return false
}

// dispatchNeedsStdin mirrors reviewrows._cmd_dispatch's body choice: inline
// words win over stdin. Reading an unused open pipe would block before owner.run
// and before its socket timeout even starts. Validation stays with the owner.
func dispatchNeedsStdin(args []string) bool {
	var words []string
	literal := false
	for i := 0; i < len(args); i++ {
		word := args[i]
		if !literal {
			switch word {
			case "--":
				literal = true
				continue
			case "--ref", "--kind", "--supersedes", "--repo", "--task", "--deadline-s", "--unit":
				i++
				if i == len(args) {
					return false
				}
				continue
			case "--new-work":
				continue
			case "-h", "--help":
				return false
			}
			if strings.HasPrefix(word, "--") {
				return false
			}
		}
		words = append(words, word)
	}
	return len(words) >= 2 && strings.Join(words[2:], " ") == ""
}

// ownerVerb forwards one verb; the flags it takes come before the verb's own words.
func ownerVerb(verb string) func(args []string) {
	return func(args []string) { runOwner(verb, args) }
}

func runOwner(verb string, args []string) {
	sockPath, keyFile, timeoutMs := "", "", ownerTimeoutMs
	if verb == "fab preread" {
		// Each configured provider leg has its own timeout. The caller may still
		// give --timeout, but a whole council is not capped by the queue default.
		timeoutMs = 0
	}
	for len(args) > 1 {
		switch args[0] {
		case "--sock":
			sockPath = args[1]
		case "--key-file":
			keyFile = args[1]
		case "--timeout":
			ms, err := strconv.Atoi(args[1])
			if err != nil || ms < 0 {
				fmt.Fprintf(os.Stderr, "%s: --timeout wants milliseconds, got %q\n", verb, args[1])
				os.Exit(2)
			}
			timeoutMs = ms
		default:
			goto parsed
		}
		args = args[2:]
	}
parsed:
	if sockPath == "" {
		sockPath = sock.Resolve()
	}
	fields := map[string]any{"verb": verb, "args": args}
	if verb == "fab preread" {
		cwd, err := os.Getwd()
		if err != nil {
			fmt.Fprintln(os.Stderr, "fab preread: caller checkout:", err)
			os.Exit(2)
		}
		fields["cwd"] = cwd
	}
	if ownerReadsBody(verb, args) {
		body, ok, err := stdinBody()
		if err != nil {
			fmt.Fprintf(os.Stderr, "%s: %v\n", verb, err)
			os.Exit(2)
		}
		if ok {
			fields["body"] = body
		}
	}
	// A listing past one page (fab dispatch list, fab owed) prints page by page as it arrives (fleetd/pager.py); resp is then
	// the rest of it, its lines already printed.
	resp, err := callOpTo(sockPath, chatKeyPath(keyFile), time.Duration(timeoutMs)*time.Millisecond, proto.Request{Op: "owner.run", Fields: fields}, os.Stdout)
	if err != nil {
		fmt.Fprintf(os.Stderr, "%s: %v\n", verb, err)
		os.Exit(2)
	}
	if !resp.OK {
		fmt.Fprintf(os.Stderr, "%s: %s\n", verb, resp.Text())
		os.Exit(2)
	}
	var data chatAnswer
	if err := json.Unmarshal(resp.Data, &data); err != nil {
		fmt.Fprintf(os.Stderr, "%s: answer: %v\n", verb, err)
		os.Exit(2)
	}
	for _, line := range data.Lines {
		fmt.Println(line)
	}
	for _, note := range data.Notes {
		fmt.Fprintln(os.Stderr, note)
	}
	os.Exit(data.RC)
}

// stdinBodyWait bounds how long a body read waits for stdin's EOF. An agent harness's stdin is an open socket that
// never closes (Claude Code's Bash tool), so an unbounded read there blocks in read(0) forever with no output.
var stdinBodyWait = cliCallTimeout

// stdinBody is the body on a pipe, a socket or a file, read to EOF within stdinBodyWait. A terminal is no body, and so is
// a terminal's /dev/null. An open stdin that sends no EOF in time is an error that names the cure, never a hang.
func stdinBody() (string, bool, error) {
	st, err := os.Stdin.Stat()
	if err != nil || st.Mode()&os.ModeCharDevice != 0 {
		return "", false, nil
	}
	raw, err := readStdinBounded(os.Stdin, stdinBodyWait)
	if err != nil {
		return "", false, err
	}
	return string(raw), len(raw) > 0, nil
}

// runOwnerDirect is `fleetc owner [--sock S] [--key-file K] <product> <verb> <args...>`, the same forward without a release pair.
func runOwnerDirect(args []string) {
	var flags []string
	for len(args) > 1 && strings.HasPrefix(args[0], "--") {
		flags, args = append(flags, args[0], args[1]), args[2:]
	}
	if len(args) < 2 {
		fmt.Fprintln(os.Stderr, "usage: fleetc owner [--sock S] [--key-file K] [--timeout MS] <fleet|fab> <verb> <args...>")
		os.Exit(2)
	}
	runOwner(args[0]+" "+args[1], append(flags, args[2:]...))
}
