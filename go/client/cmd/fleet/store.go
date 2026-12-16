package main

// The store's front. Its grammar and all policy stay with the native hooks.store
// owner (fleetd/hooks/store/commands.py and writecmd.py). routes.json routes the
// store's reads and writes here (domain store, writer new); only the unported reads
// it keeps old reach the old release.
import (
	"encoding/json"
	"fmt"
	"os"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// storeVerb serves one store verb; route.go's routeHandlers names each one, so the census reads them there.
func storeVerb(verb string) func(args []string, call routeCall) routeOutcome {
	return func(args []string, call routeCall) routeOutcome {
		return serveStore(append([]string{verb}, args...), call)
	}
}

func serveStore(args []string, call routeCall) routeOutcome {
	cwd, err := os.Getwd()
	if err != nil {
		return routeOutcome{miss: err}
	}
	// Only an implicit resolve body needs the historical readiness window.
	// Its policy comes from the same bound settings owner as the old CLI.
	body := ""
	if storeNeedsStdin(args) {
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
		if storeStdinReady(time.Duration(*setting.Value) * time.Millisecond) {
			raw, err := readStdinBounded(os.Stdin, stdinBodyWait)
			if err != nil {
				return routeOutcome{miss: err}
			}
			body = string(raw)
		}
	}
	whole := len(args) > 0 && (args[0] == "list" || args[0] == "events") && chatFiltered() != ""
	resp, err := callOp(call.socket, "", call.timeout, proto.Request{Op: "store.command", Fields: map[string]any{
		"args": args, "cwd": cwd, "stdin": body, "whole": whole,
	}})
	if err != nil {
		if id, write := storeWriteID(args); write {
			// A write whose answer was lost may still have landed (11-12: a store add
			// timed out at the client and the entry was live in the store). Say so and
			// name the check, as chat post does for its row; a blind retry of an add
			// is refused as a duplicate, so the check is the caller's next step.
			return routeOutcome{miss: fmt.Errorf("the write's outcome is unknown: %v; check with fleet store get %s", err, id)}
		}
		return routeOutcome{miss: err}
	}
	if !resp.OK {
		return routeOutcome{miss: fmt.Errorf("%s", resp.Text())}
	}
	var answer struct {
		Stdout string `json:"stdout"`
		Stderr string `json:"stderr"`
		RC     int    `json:"rc"`
		Moved  bool   `json:"moved"`
	}
	if err := json.Unmarshal(resp.Data, &answer); err != nil {
		return routeOutcome{miss: err}
	}
	if !answer.Moved {
		// A native store refusal is final. Never hand a write to another
		// runtime just because this server declined its spelling.
		fmt.Fprintln(os.Stderr, "fleet store: native owner declined this command; no old-runtime fallback")
		return routeOutcome{served: true, exit: 2}
	}
	fmt.Print(answer.Stdout)
	fmt.Fprint(os.Stderr, answer.Stderr)
	return routeOutcome{served: true, exit: answer.RC}
}

func storeNeedsStdin(args []string) bool {
	if len(args) == 0 || args[0] != "resolve" {
		return false
	}
	// The owner strips only the first project pair, then parses resolve's
	// literal tail. A bare escape marker is not itself an explicit body.
	tail := append([]string(nil), args[1:]...)
	for i, word := range tail {
		if word == "--project" {
			if i+1 == len(tail) {
				return false // malformed: the owner reports the missing name
			}
			tail = append(tail[:i], tail[i+2:]...)
			break
		}
	}
	escaped := false
	for _, word := range tail {
		if !escaped && word == "--" {
			escaped = true
			continue
		}
		if !escaped && word == "--act" {
			continue // the act to read may come on stdin, as the prompt text does
		}
		if strings.TrimSpace(word) != "" {
			return false // explicit text wins over stdin, even an open pipe
		}
	}
	return true
}

// storeWrites are the store verbs that change the store (fleetd/hooks/store/writecmd.py's
// VERBS plus add, keywords and gates): a lost answer from one of these may hide a landed write.
var storeWrites = map[string]bool{
	"add": true, "revise": true, "confirm": true, "reject": true, "xrev-clear": true,
	"practice": true, "warrant": true, "evidence": true, "supersede": true, "retire": true,
	"demote": true, "pin": true, "rescope": true, "keywords": true, "gates": true,
}

// storeWriteID names the entry a store write verb addresses, for the check line:
// add's is the first field of its pipe-delimited body; supersede's is the new id;
// every other write's is its first positional.
func storeWriteID(args []string) (string, bool) {
	if len(args) == 0 || !storeWrites[args[0]] {
		return "", false
	}
	rest := args[1:]
	switch args[0] {
	case "add":
		if len(rest) < 2 {
			return "", false
		}
		id := strings.TrimSpace(strings.Split(rest[1], "|")[0])
		return id, id != ""
	case "supersede":
		for i := len(rest) - 1; i >= 0; i-- {
			if !strings.HasPrefix(rest[i], "-") {
				return rest[i], true
			}
		}
		return "", false
	default:
		for _, word := range rest {
			if !strings.HasPrefix(word, "-") {
				return word, true
			}
		}
		return "", false
	}
}
