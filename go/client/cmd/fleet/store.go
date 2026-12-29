package main

import (
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/sock"
)

// storeVerb serves one store verb; route.go's routeHandlers names each one, so the census reads them there.
func storeVerb(verb string) func(args []string, call routeCall) routeOutcome {
	return func(args []string, call routeCall) routeOutcome {
		return serveStore(append([]string{verb}, args...), call)
	}
}

func serveStore(args []string, call routeCall) routeOutcome {
	if why := storeOtherHome(call.socket); why != "" {
		fmt.Fprintln(os.Stderr, "fleet store: "+why)
		return routeOutcome{served: true, exit: 2}
	}
	cwd, err := os.Getwd()
	if err != nil {
		return routeOutcome{miss: err}
	}
	// Only an implicit resolve body needs the historical readiness window.
	// Its policy comes from the same bound settings owner as the old CLI.
	body := ""
	needsStdin := storeNeedsStdin(args)
	if needsStdin {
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
		if storeStdinReady(time.Duration(*setting.Value) * time.Millisecond) {
			raw, err := readStdinBounded(os.Stdin, stdinBodyWait)
			if err != nil {
				return routeOutcome{miss: err}
			}
			body = string(raw)
		}
	}
	whole := len(args) > 0 && (args[0] == "list" || args[0] == "events") && chatFiltered() != ""
	// The front answers store.command at its handler deadline (fleetd.handler_deadlines_s[store.command], else
	// the route table's deadline_s, else fleetd.handler_timeout_s, 30 s): a fence wait or a backup outlasts the
	// release's 2 s read timeout, and a client that gave up first read a write as failed while it landed. The
	// budget is the op's client.op_deadline_ms, floored at that deadline; the table's own stays a floor.
	budget := call.timeout
	if ms := opTimeoutMs(call.socket, "store.command", -1); time.Duration(ms)*time.Millisecond > budget {
		budget = time.Duration(ms) * time.Millisecond
	}
	request := proto.Request{Op: "store.command", Fields: map[string]any{
		"args": args, "cwd": cwd, "stdin": body, "whole": whole,
	}}
	resp, err := callStoreOp(call.socket, budget, request)
	if err != nil {
		if needsStdin {
			err = sock.AfterRequest(err) // store.options already ran and stdin may be spent
		}
		_, dialErr := sock.IsDialError(err)
		var preDial unretried
		id, write := storeWriteID(args)
		if write && !dialErr && !errors.As(err, &preDial) && !sock.IsNativePostConnect(err) {
			// A try the client stopped waiting for is still running in the front: the same attempt joins
			// that run instead of writing twice (PROTOCOL.md "Attempts").
			var retried error
			resp, retried = callStoreOp(call.socket, budget, request)
			if retried == nil {
				err = nil
			} else {
				err = retried
			}
			if err != nil {
				// A write whose answer was lost may still have landed. Say so and name the check, as chat post does for its row; a
				// blind retry of an add is refused as a duplicate, so the check is the caller's next step.
				return routeOutcome{miss: fmt.Errorf("the write's outcome is unknown: %v; check with fleet store get %s", err, id)}
			}
		} else {
			return routeOutcome{miss: err}
		}
	}
	if !resp.OK {
		return routeOutcome{miss: frontRefusalErr(resp)}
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

func storeOtherHome(socket string) string {
	abs, err := filepath.Abs(socket)
	if err != nil {
		return ""
	}
	at := strings.LastIndex(abs, "/"+envhome.Global+"/")
	if at < 0 {
		return ""
	}
	real := func(path string) string {
		if r, err := filepath.EvalSymlinks(path); err == nil {
			return r
		}
		return filepath.Clean(path)
	}
	owner := real(abs[:at])
	named := ""
	if v, ok := envhome.Process.Env("HOME", ""); ok && v != "" {
		if home, err := envhome.FleetHome(); err == nil && real(home) != owner {
			named = "FLEET_HOME=" + home
		}
	}
	if root := os.Getenv("FLEET_STATE_ROOT"); named == "" && root != "" {
		if r, err := filepath.Abs(root); err == nil && !strings.HasPrefix(real(r)+"/", owner+"/") {
			named = "FLEET_STATE_ROOT=" + root
		}
	}
	if named == "" {
		return ""
	}
	return fmt.Sprintf("refused, nothing sent: %s names another fleet home, but this call would read and write the store of %s (socket %s). "+
		"For a toy home, run its own front and call: env -u FLEETD_SOCK -u FLEET_STATE_ROOT FLEET_HOME=TOY fleet store ... "+
		"For the store of %s, unset %s", named, owner, abs, owner, strings.SplitN(named, "=", 2)[0])
}

// callStoreOp asks the store one request with one attempt id, minted here once so every try of it shares
// the id: a try the client gave up on is still running in the front, and a later try joins that run
// instead of starting the write again (PROTOCOL.md "Attempts"). A front from before attempts refuses the
// field, and then gets the call once more without it.
func callStoreOp(sockPath string, timeout time.Duration, req proto.Request) (proto.Response, error) {
	if req.Fields == nil {
		req.Fields = map[string]any{}
	}
	if _, held := req.Fields["attempt"]; !held {
		id := make([]byte, 16)
		if _, err := rand.Read(id); err == nil {
			req.Fields["attempt"] = hex.EncodeToString(id)
		}
	}
	resp, err := callOp(sockPath, "", timeout, req)
	if err == nil && !resp.OK && resp.Error == "unsupported_field" {
		delete(req.Fields, "attempt")
		return callOp(sockPath, "", timeout, req)
	}
	return resp, err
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

var storeWrites = map[string]bool{
	"add": true, "revise": true, "confirm": true, "reject": true, "xrev-clear": true,
	"practice": true, "warrant": true, "evidence": true, "supersede": true, "retire": true,
	"demote": true, "pin": true, "rescope": true, "share": true, "keywords": true, "gates": true,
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
