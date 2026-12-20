package main


import (
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/sock"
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
		return routeOutcome{miss: frontRefusalErrText(resp, fmt.Sprintf("stdin readiness settings: %s", resp.Text()))}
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
	outcome := serveCLIText(&text, "inject")(args, call)
	outcome.miss = sock.AfterRequest(outcome.miss) // store.options already ran and stdin may be spent
	return outcome
}
