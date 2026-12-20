package main

import (
	"strings"
	"sync"

	"github.com/akapug/fleet/client/internal/hookcount"
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/sock"
)

const (
	sourceNative  = "native"
	sourcePrimary = "primary"
	sourceNone    = "none"
)

// answeredBy is the word a hooks-unanswered.jsonl row names a socket by: the primary is the Python front.
var answeredBy = map[string]string{sourceNative: "native", sourcePrimary: "python", sourceNone: "none"}

// hookSource is the front holding this process's one hook call and the native front's hand-back reason.
type hookSource struct {
	mu     sync.Mutex
	socket string
	// reason is the native front's word for handing the call back (handBack), empty until it does.
	reason string
}

// hookSock is the hook call's source; a fleetc process makes at most one hook call.
var hookSock = &hookSource{socket: sourceNone}

// publish hands the counter who holds the call now and the hand-back reason (hookcount.Source); h.mu is held.
func (h *hookSource) publish() { hookcount.Source(answeredBy[h.socket], h.reason) }

// begin publishes the call's starting state, before any socket is reached.
func (h *hookSource) begin() {
	h.mu.Lock()
	defer h.mu.Unlock()
	h.publish()
}

// dialed records the socket the call is on now.
func (h *hookSource) dialed(c *sock.Client) {
	if c == nil {
		return
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	h.socket = sourcePrimary
	if c.IsNative() {
		h.socket = sourceNative
	}
	h.publish()
}

// lostOn records a socket the call reached and lost before any answer.
func (h *hookSource) lostOn(socket string) {
	h.mu.Lock()
	defer h.mu.Unlock()
	h.socket = socket
	h.publish()
}

// handBack records that the native socket deferred, for reason, and the call goes to the primary; nothing is answered
// yet.
func (h *hookSource) handBack(reason string) {
	h.mu.Lock()
	defer h.mu.Unlock()
	h.socket, h.reason = sourceNone, reason
	h.publish()
}

// handbackReason is the native refusal's own reason: the not_moved reason, else its code (and detail), bounded.
func handbackReason(resp proto.Response) string {
	reason, cut := strings.CutPrefix(resp.Detail, "not_moved:")
	if !cut {
		reason = strings.TrimSuffix(resp.Error+":"+resp.Detail, ":")
	}
	if len(reason) > 160 {
		reason = reason[:160]
	}
	return reason
}
