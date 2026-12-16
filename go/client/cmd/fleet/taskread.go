package main

// `fab task` uses fleetd's native task routes (fleetd/ownerops.py over Follow's record), on the socket the release's
// table names, as `fab work list` is (workread.go). The arguments
// go over whole: fleetd's reader owns their policy and its output. `whole` tells it what fab/readbudget.py's filtered()
// told the old one: another program of this session reads stdout, so the listing prints whole instead of one page.

import (
	"errors"
	"fmt"
	"net"
	"os"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
)

func taskWrites(verb string) bool {
	switch verb {
	case "show", "list", "priorities", "history":
		return false
	default:
		return true // unknown operations must never imply that a write did not apply
	}
}

func taskDeadlineError(err error, timeout time.Duration, write bool) error {
	var timed net.Error
	if !errors.As(err, &timed) || !timed.Timeout() {
		return err
	}
	if write {
		return fmt.Errorf("deadline %gs passed; write may have applied; NOT retried: check task state before retrying: %w", timeout.Seconds(), err)
	}
	return fmt.Errorf("deadline %gs passed: %w", timeout.Seconds(), err)
}

// serveTaskRead answers one task read verb on the release's fleet socket. No seat key is a miss, which serve() reports
// before runRouted answers not-yet; no answer from the service is a miss too.
func serveTaskRead(verb string) func(args []string, call routeCall) routeOutcome {
	return func(args []string, call routeCall) routeOutcome {
		keyPath := chatKeyPath("")
		// A bare `show` is the verb's usage ask: fleetd's reader prints it and exits 2, as gen 1's did.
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
		c, err := sock.DialKeyForOp(call.socket, "task."+verb, timeout, key)
		if err != nil {
			return routeOutcome{miss: taskDeadlineError(err, timeout, false)}
		}
		defer c.Close()
		fields := map[string]any{"args": args, "cwd": cwd, "whole": chatFiltered() != ""}
		// A listing past one page prints page by page as it arrives (fleetd/pager.py); resp is then the rest of it.
		resp, err := c.CallOrDefer(call.socket, proto.Request{Op: "task." + verb, Fields: fields}, timeout, os.Stdout)
		if err != nil {
			return routeOutcome{miss: taskDeadlineError(err, timeout, taskWrites(verb))}
		}
		if !resp.OK {
			fmt.Fprintf(os.Stderr, "fab task %s: %s\n", verb, resp.Text())
			return routeOutcome{served: true, exit: 2}
		}
		answer, err := proto.DecodeReadAnswer(resp.Data)
		if err != nil {
			fmt.Fprintf(os.Stderr, "fab task %s: fleetd returned an %s\n", verb, err)
			return routeOutcome{served: true, exit: 2}
		}
		return routeOutcome{served: true, exit: answer.Print(os.Stdout, os.Stderr)}
	}
}
