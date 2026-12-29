package main


import (
	"errors"
	"fmt"
	"os"
	"strconv"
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
	args, ms, err := takeWorkTimeout(args)
	if err != nil {
		fmt.Fprintf(os.Stderr, "fab work %s: %s\n", verb, err)
		return routeOutcome{served: true, exit: 2}
	}
	if ms > 0 {
		timeout = time.Duration(ms) * time.Millisecond
	}
	if args == nil {
		args = []string{}
	}
	c, err := sock.DialKeyForOp(call.socket, "work."+verb, timeout, key)
	if err != nil {
		return routeOutcome{miss: err}
	}
	defer c.Close()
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
	return routeOutcome{served: true, exit: answer.Print(os.Stdout, os.Stderr), answered: c.Answered()}
}

func takeWorkTimeout(args []string) ([]string, int, error) {
	rest := make([]string, 0, len(args))
	ms := 0
	for i := 0; i < len(args); i++ {
		if args[i] == "--" {
			rest = append(rest, args[i:]...)
			break
		}
		if args[i] != "--timeout" {
			rest = append(rest, args[i])
			continue
		}
		if i+1 >= len(args) {
			return nil, 0, errors.New("--timeout needs a value")
		}
		n, err := strconv.Atoi(args[i+1])
		if err != nil || n <= 0 || int64(n) > int64((1<<63-1)/int64(time.Millisecond)) {
			return nil, 0, errors.New("--timeout needs positive milliseconds")
		}
		ms = n
		i++
	}
	return rest, ms, nil
}

func serveWorkBare(args []string, call routeCall) routeOutcome {
	if len(args) > 0 {
		fmt.Fprintf(os.Stderr, "fab work: %q is not a work verb\n", args[0])
	}
	fmt.Fprintln(os.Stderr, workverbs.BarePage())
	return routeOutcome{served: true, exit: 2}
}
