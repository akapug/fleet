package fabd

import (
	"errors"
	"fmt"
	"io"
	"os"
	"os/signal"
	"sync"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/ownkey"
)

// CancelFields names the caller just as a submit's serves does. A shared principal
// only names the box. Never invent a reason for a cross-seat cancellation.
func CancelFields(project, jobID, key, reason string) map[string]any {
	fields := map[string]any{"project": project, "job": jobID, "key": key}
	if by := Caller(); len(by) > 0 {
		fields["by"] = by
	}
	if reason != "" {
		fields["reason"] = reason
	}
	return fields
}

// Caller is the seat and session this client runs for, resolving a frozen pre-rename FLEET_CHAT_NAME via lineage.
func Caller() map[string]any {
	by := map[string]any{}
	if seat := ownkey.CurrentSeatEnv(); seat != "" {
		by["seat"] = seat
	}
	if session := os.Getenv("CLAUDE_CODE_SESSION_ID"); session != "" {
		by["session"] = session
	}
	return by
}

// CancelSettle bounds how long a signalled client follows its cancelled job before it prints what the job's log holds
// and exits: two of Follow's own 30 s job.wait windows, so one missed wake still settles (client.py CANCEL_SETTLE_S).
const CancelSettle = 60 * time.Second

// ExitCancelled is the exit a signalled client ends on: the CANCELLED job's (ExitFor).
const ExitCancelled = 130

// HeldJob follows a canonical job, which survives the loss of its client: client death alone is no wish to cancel. It goes on
// waiting without its client, and once it runs it is ended after half an hour without one. Only an explicitly
// bounded caller (--cancel-on-exit or FAB_CANCEL_ON_EXIT=1, as a caller that throws a superseded run away is)
// turns TERM/INT into cancellation; a relaunch signal is no evidence of cancellation intent, so a kept job only
// names how to follow it again. fabd still enforces the admitted wall either way.
type HeldJob struct {
	mu           sync.Mutex // held by whichever side prints the log; the other never prints
	released     bool
	stop         chan struct{}
	sigs         chan os.Signal
	cancelOnExit bool
	settle       time.Duration
	exit         func(int)
}

// HoldJob watches TERM and INT (and HUP for a kept job) until Release. A cancelling client sends job.cancel under the
// key "signal-" + the submit's key, so a resent cancel is the same one; the caller's Follow then reads the job's end. A
// second signal or CancelSettle with no end prints the job's whole log to out here and exits ExitCancelled.
func HoldJob(b *Binding, project, jobID, key string, out io.Writer, cancelOnExit bool) *HeldJob {
	return holdJob(b, project, jobID, key, out, cancelOnExit, CancelSettle, os.Exit)
}

func holdJob(b *Binding, project, jobID, key string, out io.Writer, cancelOnExit bool, settle time.Duration, exit func(int)) *HeldJob {
	if exit == nil {
		exit = os.Exit
	}
	h := &HeldJob{stop: make(chan struct{}), sigs: make(chan os.Signal, 2),
		cancelOnExit: cancelOnExit, settle: settle, exit: exit}
	signal.Notify(h.sigs, syscall.SIGTERM, syscall.SIGINT)
	if !h.cancelOnExit {
		signal.Notify(h.sigs, syscall.SIGHUP)
	}
	go h.watch(b, project, jobID, key, out)
	return h
}

func (h *HeldJob) watch(b *Binding, project, jobID, key string, out io.Writer) {
	defer signal.Stop(h.sigs)
	select {
	case <-h.stop:
		return
	case sig := <-h.sigs:
		if !h.cancelOnExit {
			h.mu.Lock()
			if h.released {
				h.mu.Unlock()
				return
			}
			errLine("%s: KEPT job %s (`fab job wait %s` follows it again): a job goes on waiting without its client; once it runs, it is ended after 30 minutes without a client; --detach keeps it always", sig, jobID, jobID)
			code := ExitCancelled
			if s, ok := sig.(syscall.Signal); ok {
				code = 128 + int(s)
			}
			h.exit(code)
			h.mu.Unlock()
			return
		}
		// Whoever read these lines may be gone (its pipe closed). A write to it then must not end this client by SIGPIPE
		// before its cancel is sent.
		signal.Notify(make(chan os.Signal, 1), syscall.SIGPIPE)
		errLine("%s: cancelling job %s; its log prints when it ends (a second signal prints it now)", sig, jobID)
		// The cancel and the log ride connections of their own: a master started now would outlive this client.
		EndShared()
		var ended *Unchanged
		if _, err := JobCancel(b, project, jobID, "signal-"+key,
			fmt.Sprintf("its submitting client got %s and was asked to cancel on exit", sig)); errors.As(err, &ended) {
			errLine("%s", ended.Line)
		} else if err != nil {
			errLine("job %s cancel: %v; the job may still run (fab job cancel %s)", jobID, err, jobID)
		}
	}
	// The caller's own Follow reads the job's end and Releases, which prints its log on the main path.
	settle := h.settle
	if settle < 0 {
		settle = 0
	}
	timer := time.NewTimer(settle)
	defer timer.Stop()
	select {
	case <-h.stop:
		return
	case <-h.sigs:
	case <-timer.C:
		errLine("job %s did not end within %s of its cancellation; printing its log so far", jobID, h.settle)
	}
	h.mu.Lock()
	if h.released {
		h.mu.Unlock()
		return
	}
	_ = PrintWholeLog(b, project, jobID, out, os.Stderr)
	h.exit(ExitCancelled)
	h.mu.Unlock()
}

// Release ends the watch; the caller then holds the print and keeps it.
func (h *HeldJob) Release() {
	if h == nil {
		return
	}
	h.mu.Lock()
	if h.released {
		h.mu.Unlock()
		return
	}
	h.released = true
	signal.Stop(h.sigs)
	close(h.stop)
	h.mu.Unlock()
}
