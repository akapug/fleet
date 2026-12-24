package main

import (
	"errors"
	"fmt"
	"io"
	"os"
	"os/signal"
	"strings"
	"sync"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

// cancelSettle bounds how long a signalled client follows its cancelled job
// before it prints what the job's log holds and exits: two of follow's own
// 30 s job.wait windows (fabd.Follow), so one missed wake still settles.
const cancelSettle = 60 * time.Second

// exitCancelled is the exit a signalled client ends on: the CANCELLED job's.
const exitCancelled = 130

// endShared is fabd.EndShared; a var so a test sees the signalled client call it.
var endShared = fabd.EndShared

// heldJob follows a canonical job, which survives client loss by default.
// Only --cancel-on-exit (the push rung's bounded caller), or disabling
// client.keep_on_loss, turns TERM/INT into cancellation. Relaunch signals
// carry no cancellation intent. fabd still enforces the admitted wall.
type heldJob struct {
	mu           sync.Mutex // held by whichever side prints the log; the other never prints
	stop         chan struct{}
	sigs         chan os.Signal
	cancelOnExit bool
	exit         func(int)
}

func holdJob(binding *fabd.Binding, project, jobID, key string, out io.Writer, cancelOnExit bool) *heldJob {
	h := &heldJob{stop: make(chan struct{}), sigs: make(chan os.Signal, 2),
		cancelOnExit: cancelOnExit || !fabd.KeepOnLoss(binding), exit: os.Exit}
	signal.Notify(h.sigs, syscall.SIGTERM, syscall.SIGINT)
	if !h.cancelOnExit {
		signal.Notify(h.sigs, syscall.SIGHUP)
	}
	go h.watch(binding, project, jobID, key, out)
	return h
}

func (h *heldJob) watch(binding *fabd.Binding, project, jobID, key string, out io.Writer) {
	select {
	case <-h.stop:
		return
	case sig := <-h.sigs:
		if !h.cancelOnExit {
			errf("%s: KEPT job %s (`fab job wait %s` follows it again): a job goes on waiting without its client; once it runs, it is ended after client.lost_grace_s seconds without a client; --detach keeps it always; gates: `fab gate reconcile`", sig, jobID, jobID)
			h.exit(128 + int(sig.(syscall.Signal)))
			return
		}
		// Whoever read these lines may be gone (its pipe closed). A write to it then must not end this client by SIGPIPE
		// before its cancel is sent.
		signal.Notify(make(chan os.Signal, 1), syscall.SIGPIPE)
		errf("%s: cancelling job %s; its log prints when it ends (a second signal prints it now)", sig, jobID)
		// The cancel and the log ride connections of their own: a master started now would outlive this client.
		endShared()
		cancelKey := "signal-" + key
		fields := cancelFields(project, jobID, cancelKey,
			fmt.Sprintf("its submitting client got %s and was asked to cancel on exit", sig))
		if _, err := fabd.CallRetrying(binding, proto.Request{Op: "job.cancel", Fields: fields}, cancelKey); err != nil {
			errf("job %s cancel: %v; the job may still run (fab job cancel %s)", jobID, err, jobID)
		}
	}
	select {
	case <-h.stop:
		return
	case <-h.sigs:
	case <-time.After(cancelSettle):
		errf("job %s did not end within %s of its cancellation; printing its log so far", jobID, cancelSettle)
	}
	h.mu.Lock() // never released: the main path, if it gets here later, prints nothing
	_ = fabd.PrintWholeLog(binding, project, jobID, out, os.Stderr)
	os.Exit(exitCancelled)
}

// release ends the watch; the caller then holds the print and keeps it.
func (h *heldJob) release() {
	h.mu.Lock()
	signal.Stop(h.sigs)
	close(h.stop)
}

func submitRetrying(binding *fabd.Binding, fields map[string]any, key string) (map[string]any, error) {
	reply, err := fabd.CallRetrying(binding, proto.Request{Op: "job.submit", Fields: fields}, key)
	var ref *fabd.Refused
	if err == nil || !errors.As(err, &ref) || ref.Code != "UNKNOWN_FIELD" {
		return reply, err
	}
	var dropped []string
	for _, word := range strings.Split(ref.Detail, ",") {
		if (word == "attached" && fields["attached"] == true) || (word == "supersede_key" && fields["supersede_key"] != nil) ||
			(word == "lane_head" && fields["lane_head"] != nil) ||
			(word == "serves" && fields["serves"] != nil) {
			dropped = append(dropped, word)
		}
	}
	if len(dropped) == 0 {
		return reply, err
	}
	for _, word := range dropped {
		delete(fields, word)
	}
	errf("fabd refused the %s hint (an older server); submitting once without it", strings.Join(dropped, " and "))
	return fabd.CallRetrying(binding, proto.Request{Op: "job.submit", Fields: fields}, key)
}
