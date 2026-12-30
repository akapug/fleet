package main


import (
	"bytes"
	"errors"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"slices"
	"strings"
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

var taskFilterCheck = chatFiltered

// taskWhole says whether this task call should ask fleetd for unbudgeted output without
// scanning /proc when the answer is already fixed: write verbs never page under
// read.budget_bytes, and --json (before --) always prints whole.
func taskWhole(verb string, args []string) bool {
	if taskWrites(verb) {
		return false
	}
	return taskJSON(args) || taskFilterCheck() != ""
}

func taskJSON(args []string) bool {
	for _, arg := range args {
		if arg == "--" {
			break
		}
		if arg == "--json" {
			return true
		}
	}
	return false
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
		if verb == "comment" && slices.Contains(args, "--stdin") {
			stripped := make([]string, 0, len(args))
			for _, a := range args {
				if a != "--stdin" {
					stripped = append(stripped, a)
				}
			}
			body, err := readStdinBounded(os.Stdin, stdinBodyWait)
			if err != nil {
				return routeOutcome{served: true, exit: 2}
			}
			if len(bytes.TrimSpace(body)) == 0 {
				fmt.Fprintln(os.Stderr, "fab task comment: --stdin carried no text")
				return routeOutcome{served: true, exit: 2}
			}
			args = append(stripped, string(bytes.TrimSpace(body)))
		}
		c, err := sock.DialKeyForOp(call.socket, "task."+verb, timeout, key)
		if err != nil {
			return routeOutcome{miss: taskDeadlineError(err, timeout, false)}
		}
		defer c.Close()
		fields := map[string]any{"args": args, "cwd": cwd, "whole": taskWhole(verb, args)}
		resp, err := c.CallOrDefer(call.socket, proto.Request{Op: "task." + verb, Fields: fields}, timeout, os.Stdout)
		if err != nil {
			return routeOutcome{miss: taskDeadlineError(err, timeout, taskWrites(verb))}
		}
		if !resp.OK {
			product, reason := "fab", resp.Text()
			if resp.Error == "task_unavailable" && !taskJSON(args) {
				// The fleet alias has already become fab by dispatch. Name the entry the user ran.
				product = filepath.Base(os.Args[0])
				if !taskTransientUnavailable(resp.Detail) {
					reason += "; keep the task files intact and ask the operator to verify the task record before retrying"
				}
			}
			fmt.Fprintf(os.Stderr, "%s task %s: %s\n", product, verb, reason)
			return routeOutcome{served: true, exit: 2}
		}
		answer, err := proto.DecodeReadAnswer(resp.Data)
		if err != nil {
			fmt.Fprintf(os.Stderr, "fab task %s: fleetd returned an %s\n", verb, err)
			return routeOutcome{served: true, exit: 2}
		}
		return routeOutcome{served: true, exit: answer.Print(os.Stdout, os.Stderr), answered: c.Answered()}
	}
}

// taskTransientUnavailable distinguishes a startup fold warm or transient fold-lock wait from a corrupt or
// unreadable task ledger, so callers are not falsely told to verify task files during a version rollover.
func taskTransientUnavailable(detail string) bool {
	return strings.Contains(detail, "being read in after a new version") ||
		strings.Contains(detail, "fold lock busy")
}
