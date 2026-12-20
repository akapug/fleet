// Explicit signed staging front. No release routes or environment identity fallbacks.
package main

import (
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
)

func runProjectState(verb string, args []string) {
	os.Exit(projectState(verb, args, os.Stdout, os.Stderr))
}

func projectState(verb string, args []string, out, errOut io.Writer) int {
	fs := flag.NewFlagSet(verb, flag.ContinueOnError)
	fs.SetOutput(errOut)
	path := fs.String("sock", "", "explicit fleetd socket")
	keyPath := fs.String("key-file", "", "explicit caller key")
	timeoutMS := fs.Int("timeout", -1, "per-call deadline milliseconds (default: the op's client.op_deadline_ms)")
	if fs.Parse(args) != nil {
		return 2
	}
	tail := fs.Args()
	fields := map[string]any{}
	op := ""
	if verb == "team" && len(tail) == 1 {
		switch tail[0] {
		case "set", "seed", "history", "capacity":
			// Old subverbs must never become a project read or mutation.
		default:
			op = "team.read"
			fields["key"] = tail[0]
		}
	}
	if verb == "roots" && len(tail) == 2 && tail[0] == "plan" {
		op = "roots.plan"
		fields["key"] = tail[1]
	}
	if verb == "roots" && len(tail) == 3 && tail[0] == "path" {
		op = "roots.path"
		fields["key"] = tail[1]
		fields["rel"] = tail[2]
	}
	if op == "" || !filepath.IsAbs(*path) || !filepath.IsAbs(*keyPath) || *timeoutMS < -1 || *timeoutMS == 0 {
		fmt.Fprintln(errOut, "basic read only: team KEY | roots plan KEY | roots path KEY REL; explicit --sock ABS --key-file ABS required; migration/copy/rollback/team mutation/roster/allocation unavailable")
		return 2
	}
	key, err := seatkey.Load(*keyPath)
	if err != nil {
		fmt.Fprintln(errOut, "UNKNOWN: identity binding unavailable")
		return 1
	}
	timeout := time.Duration(opTimeoutMs(*path, op, *timeoutMS)) * time.Millisecond
	client, err := sock.DialKeyForOp(*path, op, timeout, key)
	if err != nil {
		fmt.Fprintln(errOut, "UNKNOWN: project service unavailable")
		return 1
	}
	defer client.Close()
	response, err := client.CallOrDefer(*path, proto.Request{Op: op, Fields: fields}, timeout, nil)
	if err != nil {
		fmt.Fprintln(errOut, "UNKNOWN: project service unavailable")
		return 1
	}
	if !response.OK {
		fmt.Fprintln(errOut, response.Text())
		return 1
	}
	var state struct {
		State string `json:"state"`
	}
	if json.Unmarshal(response.Data, &state) != nil || state.State != "KNOWN" {
		fmt.Fprintln(errOut, "UNKNOWN: invalid project response")
		return 1
	}
	encoder := json.NewEncoder(out)
	encoder.SetIndent("", "  ")
	encoder.SetEscapeHTML(false)
	if encoder.Encode(json.RawMessage(response.Data)) != nil {
		return 1
	}
	return 0
}
