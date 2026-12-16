package main

// `fab work list`: fleetd's work.list read (fleetd/workreadops.py), on the socket the release's table names, as the fab
// words whose record the fleet service holds are (fab dispatch, fab owed). The selectors go over whole: fleetd's reader
// owns their policy and its output. fabc sends the same op for a caller outside a release (client/cmd/fabc/reads.go).
// `fab work claim|release|stash` are the same shape on work.claim|release|stash: one call to the resident, which holds
// the claims flock and writes the one lease store `fab work list` reads (fabd/workverb.py lease_command). `fab work gc`
// is work.gc and gen 1's `fab work reap` work.reap, the same pass (fabd/workgc.py). Bare `fab work` prints the work verbs.

import (
	"fmt"
	"os"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
	"github.com/akapug/fleet/client/internal/workverbs"
)

// workListTimeout is fabc's per-phase default for the same read, used when the table names none.
const workListTimeout = 2000 * time.Millisecond

// workLeaseTimeout is the least a lease verb waits: a claim cuts a room and a release proves landedness and may remove
// one, each git work under the claims flock, past a read's deadline.
const workLeaseTimeout = 120 * time.Second

// serveWorkList answers on the release's fleet socket. No seat key leaves the verb to the old release, as a cli.run verb
// with none does; no answer from the service is a miss, which serve() reports before the old release reads it.
func serveWorkList(args []string, call routeCall) routeOutcome {
	return serveWorkOp("list", args, call)
}

// serveWorkVerb is `fab work VERB` for a lease verb. With no seat key it says so: a write has no anonymous form.
func serveWorkVerb(verb string) func(args []string, call routeCall) routeOutcome {
	return func(args []string, call routeCall) routeOutcome {
		if chatKeyPath("") == "" {
			fmt.Fprintf(os.Stderr, "fab work %s: no seat key (set FLEETD_KEY_FILE): this verb is served by fleetd\n", verb)
			return routeOutcome{served: true, exit: 2}
		}
		if call.timeout < workLeaseTimeout {
			call.timeout = workLeaseTimeout
		}
		return serveWorkOp(verb, args, call)
	}
}

func serveWorkOp(verb string, args []string, call routeCall) routeOutcome {
	keyPath := chatKeyPath("")
	if keyPath == "" {
		return routeOutcome{}
	}
	key, err := seatkey.Load(keyPath)
	if err != nil {
		return routeOutcome{miss: err}
	}
	cwd, err := os.Getwd()
	if err != nil {
		return routeOutcome{miss: err}
	}
	timeout := call.timeout
	if timeout <= 0 {
		timeout = workListTimeout
	}
	if args == nil {
		args = []string{}
	}
	c, err := sock.DialKeyForOp(call.socket, "work."+verb, timeout, key)
	if err != nil {
		return routeOutcome{miss: err}
	}
	defer c.Close()
	// A listing past one page prints page by page as it arrives (fleetd/pager.py); resp is then the rest of it.
	resp, err := c.CallOrDefer(call.socket, proto.Request{Op: "work." + verb, Fields: map[string]any{"args": args, "cwd": cwd}}, timeout, os.Stdout)
	if err != nil {
		return routeOutcome{miss: err}
	}
	if !resp.OK {
		fmt.Fprintf(os.Stderr, "fab work %s: %s\n", verb, resp.Text())
		return routeOutcome{served: true, exit: 2}
	}
	answer, err := proto.DecodeReadAnswer(resp.Data)
	if err != nil {
		fmt.Fprintf(os.Stderr, "fab work %s: fleetd returned an %s\n", verb, err)
		return routeOutcome{served: true, exit: 2}
	}
	return routeOutcome{served: true, exit: answer.Print(os.Stdout, os.Stderr)}
}

// serveWorkBare is bare `fab work` and any word under it no row names: the usage, exit 2 as gen 1's bare verb (asked-for
// help never reaches here: fronthelp.go nativeReadHelp hands it to the read client). A gen 1 work verb 0.1 does not serve
// has its own not_yet row, which routes before this. The page it prints is workverbs.BarePage, the one table that also
// renders the usage page `fab work --help` answers (cmd/fabc/reads.go), so neither page can name a flag the other
// leaves out.
func serveWorkBare(args []string, call routeCall) routeOutcome {
	if len(args) > 0 {
		fmt.Fprintf(os.Stderr, "fab work: %q is not a work verb\n", args[0])
	}
	fmt.Fprintln(os.Stderr, workverbs.BarePage())
	return routeOutcome{served: true, exit: 2}
}
