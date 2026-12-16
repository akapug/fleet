package main

// `fleet inject`: fleetd's cli.run serves it (fleetd/injectverb.py) with the prompt hook's own function calls. Only the
// stdin read lives here: the text comes on stdin when the call names none inline, read when stdin holds a body within the
// window the store's reads use (store.options, setting argv.stdin_body_window_ms), and never from a terminal.

import (
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// injectValued are the flags whose next word is their value, never the text.
var injectValued = map[string]bool{"--project": true, "--hours": true}

// injectWantsStdin: the call reads a text (it is no report and asks no help) and names none inline.
func injectWantsStdin(args []string) bool {
	for i := 0; i < len(args); i++ {
		switch a := args[i]; {
		case a == "--use-report" || a == "--help" || a == "-h":
			return false
		case injectValued[a]:
			i++
		case !strings.HasPrefix(a, "-"):
			return false
		}
	}
	return true
}

func serveInject(args []string, call routeCall) routeOutcome {
	if !injectWantsStdin(args) {
		return serveCLI("inject")(args, call)
	}
	resp, err := callOp(call.socket, "", call.timeout, proto.Request{Op: "store.options"})
	if err != nil {
		return routeOutcome{miss: err}
	}
	if !resp.OK {
		return routeOutcome{miss: fmt.Errorf("stdin readiness settings: %s", resp.Text())}
	}
	var setting struct {
		Value *int `json:"stdin_window_ms"`
	}
	if err := json.Unmarshal(resp.Data, &setting); err != nil {
		return routeOutcome{miss: err}
	}
	if setting.Value == nil || *setting.Value < 0 {
		return routeOutcome{miss: fmt.Errorf("invalid stdin readiness window")}
	}
	text := ""
	if storeStdinReady(time.Duration(*setting.Value) * time.Millisecond) {
		raw, err := readStdinBounded(os.Stdin, stdinBodyWait)
		if err != nil {
			return routeOutcome{miss: err}
		}
		text = string(raw)
	}
	return serveCLIText(&text, "inject")(args, call)
}
