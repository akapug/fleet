package main


import (
	"time"

	"github.com/akapug/fleet/client/internal/sock"
)

// opTimeoutMs resolves the read budget one op's call gets: an explicit --timeout (timeoutMs >= 0) always wins;
// the auto sentinel the flag defaults carry (-1) takes the op's setting.
func opTimeoutMs(sockPath, op string, timeoutMs int) int {
	if timeoutMs >= 0 {
		return timeoutMs
	}
	return sock.OpDeadlineMs(sockPath, op)
}

// callTimeout is a chatScan verb's bound: an explicit --timeout (timed) always wins; otherwise the op's
// setting, never under the ms the scan carries (its 2000 default, or a verb's own floor like the break-glass
// ack's 150 s).
func (t chatTransport) callTimeout(sockPath, op string) time.Duration {
	if t.timed {
		return time.Duration(t.timeoutMs) * time.Millisecond
	}
	ms := sock.OpDeadlineMs(sockPath, op)
	if ms < t.timeoutMs {
		ms = t.timeoutMs
	}
	return time.Duration(ms) * time.Millisecond
}
