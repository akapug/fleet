package main

import (
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
)

var (
	landServiceSubs           = []string{"check", "revert", "withdraw", "batch", "on-main"}
	landServiceElsewhere      = []string{"report", "trains", "-h", "--help", "help"}
	landServiceElsewhereFlags = []string{"--fix", "--via-fabd", "--json", "--past-jam"}
)

func serveLandService(args []string, call routeCall) routeOutcome {
	if !landServiceServes(args) {
		return serveLand(args, call)
	}
	socket := call.socket
	if explicit := os.Getenv("FLEETD_SOCK"); explicit != "" {
		socket = explicit
	}
	answer, err := landServiceCall(socket, append([]string{"land"}, args...))
	if err != nil {
		// The call may have reached the service: what it did is in its land record, never guessed here.
		fmt.Fprintf(os.Stderr, "fleet land: the land service's answer did not arrive: %v; what this land did is UNKNOWN here: read `fleet land report` before landing again\n", err)
		landAnnounceExit(1, call.verb)
		return routeOutcome{served: true, exit: 1}
	}
	if answer.NotMoved {
		fmt.Fprintln(os.Stderr, "fleet land: the land service sent an answer that is not a land's")
		landAnnounceExit(1, call.verb)
		return routeOutcome{served: true, exit: 1}
	}
	return routeOutcome{served: true, exit: cliFinish(answer)}
}

// landServiceCall is one land asked of the service: cli.run with one attempt id for the whole land. A land outlives the
// front's handler deadline (fleetd.handler_timeout_s) whenever its push runs tests, and the front answers handler_deadline
// while the land runs on; the same request with the same attempt joins that run (the front's attempts memo) instead of
// starting another, so this asks again for as long as the front says the land is still running. The client keeps no budget
// of its own: only the service knows how long a land may take (its push clocks for every push it makes, its reads, and
// its turn behind the other lands of one destination), and the service ends every land by those clocks. A try that gets no
// answer, or any other refusal, ends the wait, and what the land did is then read from its record.
func landServiceCall(socket string, words []string) (cliAnswer, error) {
	var answer cliAnswer
	keyPath := chatKeyPath("")
	if keyPath == "" {
		return answer, errors.New("no seat key (pass --key-file or set FLEETD_KEY_FILE)")
	}
	key, err := seatkey.Load(keyPath)
	if err != nil {
		return answer, err
	}
	cwd, err := os.Getwd()
	if err != nil {
		return answer, fmt.Errorf("no working directory to land from: %w", err)
	}
	raw := make([]byte, 16)
	if _, err := rand.Read(raw); err != nil {
		return answer, fmt.Errorf("no attempt id for this land: %w", err)
	}
	fields := map[string]any{"words": words, "cwd": cwd, "session": chatSession(), "attempt": hex.EncodeToString(raw)}
	backoff := 100 * time.Millisecond
	for {
		c, err := sock.DialKey(socket, cliCallTimeout, key)
		if err != nil {
			return answer, err
		}
		resp, err := c.Call(proto.Request{Op: "cli.run", Fields: fields}, cliCallTimeout)
		c.Close()
		if err != nil {
			return answer, err
		}
		if !resp.OK {
			if resp.Error == "handler_deadline" {
				time.Sleep(jittered(backoff))
				if backoff *= 2; backoff > 2*time.Second {
					backoff = 2 * time.Second
				}
				continue
			}
			return answer, errors.New(resp.Text())
		}
		if err := json.Unmarshal(resp.Data, &answer); err != nil {
			return answer, fmt.Errorf("cli.run answer: %w", err)
		}
		return answer, nil
	}
}

func landServiceServes(args []string) bool {
	if len(args) > 0 && landIn(landServiceSubs, args[0]) {
		return true
	}
	if len(args) > 0 && landIn(landServiceElsewhere, args[0]) {
		return false
	}
	for _, a := range args {
		if name, _, _ := strings.Cut(a, "="); landIn(landServiceElsewhereFlags, name) {
			return false
		}
	}
	return true
}
