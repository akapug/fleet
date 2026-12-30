package fabd

import (
	"context"
	"encoding/base64"
	"errors"
	"fmt"
	"io"
	"os"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

const (
	logPageLimit   = 1 << 20
	waitTimeoutMS  = 30000
	pageWaitMS     = 5000 // between two pages of a running job's log, where fabd holds no log reads
	UnknownExitEnv = "FABD_EXIT_UNKNOWN"
)

func ServedBy(row map[string]any) string {
	serves, _ := row["serves"].(map[string]any)
	parts := make([]string, 0, 2)
	for _, name := range []string{"seat", "lane"} {
		if text, ok := serves[name].(string); ok && strings.TrimSpace(text) != "" {
			parts = append(parts, strings.TrimSpace(text))
		}
	}
	if len(parts) == 0 {
		return "unnamed"
	}
	return strings.Join(parts, "/")
}

// QueueSummary renders only queue evidence: a retry lower bound is not a placement ETA.
func QueueSummary(doc map[string]any) string {
	queue, _ := doc["queue"].(map[string]any)
	waited := "queued age unknown"
	age, hasAge := queue["waited_s"]
	if !hasAge {
		age = doc["waited_s"]
	}
	if age != nil {
		waited = "queued age " + PyStr(age) + "s since submission"
	}
	retry := "next attempt unknown"
	if deadline := queue["next_attempt_at"]; deadline != nil {
		retry = "next attempt not before epoch " + PyStr(deadline)
	}
	return QueueReason(doc) + "; " + waited + wallLeft(doc) + "; " + retry + "; placement ETA unknown"
}

// QueueReason is why a waiting job has no node: fabd's last word on it, after what its caller holds it to.
func QueueReason(doc map[string]any) string {
	queue, _ := doc["queue"].(map[string]any)
	reason := "placement reason unknown (not yet reported)"
	if Truthy(doc["reason"]) {
		reason = PyStr(doc["reason"])
	}
	if Truthy(queue["waiting_on"]) {
		reason = "waiting on the caller: " + PyStr(queue["waiting_on"]) + "; " + reason
	}
	return reason
}

// wallLeft says what a waiting job has left of the wall its caller declared: waiting takes none of it. Empty with
// no declared wall, and for a row that carries none (the queued rows of status and capacity).
func wallLeft(doc map[string]any) string {
	declared, ok := NumIntOK(doc["declared_wall_ms"])
	if !ok || doc["wall_by_ms"] != nil {
		return ""
	}
	left, ok := NumIntOK(doc["yield_wall_left_ms"])
	if !ok {
		left = declared
	}
	return fmt.Sprintf("; wall %d of %d s left, not running while it waits", left/1000, declared/1000)
}

// Follow is client.py's follow(): the job.wait long-poll loop.
func Follow(b *Binding, project, jobID string, quiet bool) (map[string]any, error) {
	return FollowSeeing(b, project, jobID, quiet, nil)
}

// FollowSeeing is Follow that hands each job doc it reads to see before the terminal check.
func FollowSeeing(b *Binding, project, jobID string, quiet bool, see func(map[string]any)) (map[string]any, error) {
	return FollowSeeingVia(b, project, jobID, quiet, see, CallFollowing)
}

func waitJobDoc(jobID string, reply map[string]any) (map[string]any, any, error) {
	job, ok := reply["job"].(map[string]any)
	if !ok {
		return nil, nil, fmt.Errorf("fabd job.wait reply carried no job object")
	}
	if err := checkJobIdentity("job.wait", jobID, job); err != nil {
		return nil, nil, err
	}
	revision, ok := job["revision"]
	if !ok {
		return nil, nil, fmt.Errorf("fabd job.wait job carried no revision")
	}
	return job, revision, nil
}

// checkJobIdentity leaves a follow UNKNOWN when a reply names another job or no job.
func checkJobIdentity(op, asked string, job map[string]any) error {
	id := Str(job["job_id"])
	if id != "" && id == asked {
		return nil
	}
	got := "a record with no job id"
	if id != "" {
		got = id + "'s record"
	}
	return &Unreachable{Msg: fmt.Sprintf("%s %s: fabd answered with %s, not this job's; %s's outcome is UNKNOWN"+
		" to this client, and `fab job wait %s` follows it again", op, asked, got, asked, asked)}
}

func silentJobEvery(b *Binding) time.Duration {
	var gw *Door
	if b != nil {
		gw = b.Gateway
	}
	if n := doorSetting(gw, "job_silent_min"); n > 0 {
		return time.Duration(n) * time.Minute
	}
	return 0
}

// busyCores is the job doc's busy.cores: what a live job uses now, over its busy window (server.rs's
// job_doc_with_snapshot). Absent before two readings — never a zero nobody measured.
func busyCores(job map[string]any) (float64, bool) {
	busy, ok := job["busy"].(map[string]any)
	if !ok {
		return 0, false
	}
	return Number(busy["cores"])
}

type silentSays struct {
	every  time.Duration
	newsAt time.Time
	coreS  float64 // core-seconds counted over every doc the follow read
	atWord float64 // coreS the last time a word was said
	read   bool    // a busy reading was counted since the last word
	prevAt time.Time
	seen   bool
	tail   func() string // the job log's last lines as a name of what runs, or "" (best effort, read when due)
}

func newSilentSays(every time.Duration) *silentSays {
	return &silentSays{every: every, newsAt: time.Now()}
}

// observe counts this doc's busy reading over the interval since the previous doc and marks news: a changed
// state line or a printed note means the job is not silent.
func (s *silentSays) observe(job map[string]any, now time.Time, news bool) {
	if s.seen {
		if cores, ok := busyCores(job); ok {
			s.coreS += cores * now.Sub(s.prevAt).Seconds()
			s.read = true
		}
	}
	s.prevAt, s.seen = now, true
	if news {
		s.newsAt, s.atWord, s.read = now, s.coreS, false
	}
}

// due reports whether the job has had no news for every.
func (s *silentSays) due(now time.Time) bool {
	return s.every > 0 && now.Sub(s.newsAt) >= s.every
}

func (s *silentSays) word(jobID string, now time.Time) {
	used := "its CPU use is not known"
	if s.read {
		used = fmt.Sprintf("%.1f core-s used since the last word", s.coreS-s.atWord)
	}
	if name := s.tailName(); name != "" {
		errLine("job %s: still running, no change of state for %s; %s; the log's last line names it: %s",
			jobID, s.every, used, name)
	} else {
		errLine("job %s: still running, no change of state for %s; %s", jobID, s.every, used)
	}
	s.newsAt, s.atWord, s.read = now, s.coreS, false
}

// tailName reads the job log's last lines when the caller gave a tail, and names the test they last said is running.
// It is best effort: a log that cannot be read now, or one whose last test line already carries a verdict, names
// nothing, and the silence stands.
func (s *silentSays) tailName() string {
	if s.tail == nil {
		return ""
	}
	return hungTestNames([]byte(s.tail()))
}

// FollowSeeingVia follows with a caller-supplied wait transport.
func FollowSeeingVia(b *Binding, project, jobID string, quiet bool, see func(map[string]any), wait func(*Binding, proto.Request) (map[string]any, error)) (map[string]any, error) {
	return followVia(b, project, jobID, quiet, see, wait, time.Time{})
}

// ErrWaitDeadline ends a [FollowUntil] before a terminal job record is observed.
var ErrWaitDeadline = errors.New("fab: the wait reached its timeout before a terminal job state was observed")

// WaitDeadlineMessage describes the last observed state without implying that a queued job has started.
func WaitDeadlineMessage(jobID, timeout string, last map[string]any) string {
	state := "no state read, fabd did not answer"
	if last != nil {
		state = "last observed state: " + PyStr(last["state"])
	}
	return fmt.Sprintf("job %s: the wait ended on its --timeout %s; %s; `fab job wait %s` goes on from there", jobID, timeout, state, jobID)
}

const waitAnswerGrace = 2 * time.Second

// FollowUntil returns the last observed job with ErrWaitDeadline if the deadline arrives before a terminal state.
// A zero deadline never ends the wait.
func FollowUntil(b *Binding, project, jobID string, quiet bool, deadline time.Time) (map[string]any, error) {
	if deadline.IsZero() {
		return followVia(b, project, jobID, quiet, nil, CallFollowing, deadline)
	}
	// The caller's limit also ends the redials of a door that is down; an answer fabd sends at the limit still has time to come.
	ctx, cancel := context.WithDeadline(context.Background(), deadline.Add(waitAnswerGrace))
	defer cancel()
	return followVia(b, project, jobID, quiet, nil, func(b *Binding, request proto.Request) (map[string]any, error) {
		return CallFollowingContext(ctx, b, request)
	}, deadline)
}

func followVia(b *Binding, project, jobID string, quiet bool, see func(map[string]any), wait func(*Binding, proto.Request) (map[string]any, error), deadline time.Time) (map[string]any, error) {
	return followViaEvery(b, project, jobID, quiet, see, wait, deadline, silentJobEvery(b))
}

func followViaEvery(b *Binding, project, jobID string, quiet bool, see func(map[string]any), wait func(*Binding, proto.Request) (map[string]any, error), deadline time.Time, every time.Duration) (map[string]any, error) {
	b, end := FollowScope(b, project)
	defer end()
	if b != nil {
		own := *b // a copy: the lead mark is this follow's, never its caller's binding
		b = &own
	}
	silent := newSilentSays(every)
	if b != nil {
		silent.tail = func() string {
			read := context.Background()
			if !deadline.IsZero() {
				var cancel context.CancelFunc
				read, cancel = context.WithDeadline(context.Background(), deadline)
				defer cancel()
			}
			var buf strings.Builder
			if err := LastLinesContext(read, b, project, jobID, 40, &buf); err != nil {
				return ""
			}
			return buf.String()
		}
	}
	var seen any
	var last map[string]any
	var lastLine, saidNote string
	for {
		waitMS := int64(waitTimeoutMS)
		if !deadline.IsZero() {
			waitMS = max(1, min(waitMS, time.Until(deadline).Milliseconds()))
		}
		reply, err := wait(b, proto.Request{Op: "job.wait", Fields: map[string]any{
			"project": project, "job": jobID, "seen_revision": seen, "timeout_ms": waitMS,
		}})
		if errors.Is(err, context.DeadlineExceeded) && !deadline.IsZero() && !time.Now().Before(deadline) {
			return last, ErrWaitDeadline
		}
		if err != nil {
			return nil, err
		}
		job, revision, err := waitJobDoc(jobID, reply)
		if err != nil {
			return nil, err
		}
		seen, last = revision, job
		if b != nil && LeadJob(job) {
			b.lead = true
		}
		state, ok := job["state"]
		if !ok {
			return nil, fmt.Errorf("fabd job.wait job carried no state")
		}
		node, ok := job["node"]
		if !ok {
			return nil, fmt.Errorf("fabd job.wait job carried no node")
		}
		terminal, ok := job["terminal"]
		if !ok {
			return nil, fmt.Errorf("fabd job.wait job carried no terminal")
		}
		nodeText := "-"
		if Truthy(node) {
			nodeText = PyStr(node)
		}
		line := PyStr(state) + " " + nodeText
		if phase, ok := job["phase"]; ok && Truthy(phase) {
			line += " " + PyStr(phase)
		}
		if reason, ok := job["reason"]; ok && Truthy(reason) {
			line += " (" + PyStr(reason) + ")"
		}
		if Str(state) == "ACCEPTED" {
			line = PyStr(state) + " " + nodeText + " (" + QueueSummary(job) + ")"
		}
		noteNews := false
		// An ended job's note says why it was placed as it was: said now it reads as a refusal of this wait.
		if note := Str(job["placement_note"]); !Truthy(terminal) && note != "" && note != saidNote {
			if said := quietNote(note, quiet); said != "" {
				errLine("job %s: %s", jobID, said)
				noteNews = true
			}
			saidNote = note
		}
		changed := line != lastLine
		lastLine = line
		if !quiet && changed {
			errLine("job %s: %s", jobID, line)
		}
		if see != nil {
			see(job)
		}
		if Truthy(terminal) {
			return job, nil
		}
		if s, ok := state.(string); ok && s == "UNKNOWN" {
			errLine("job %s is UNKNOWN: %s. It is not repeated automatically. Next: read the node, then"+
				" `fab job reconcile %s not-started|failed`", jobID, PyStr(job["reason"]), jobID)
			return job, nil
		}
		if !deadline.IsZero() && !time.Now().Before(deadline) {
			return job, ErrWaitDeadline
		}
		now := time.Now()
		silent.observe(job, now, changed || noteNews)
		if silent.due(now) {
			silent.word(jobID, now)
		}
	}
}

func nextLogOffset(reply map[string]any, offset int64, done bool, kind string) (int64, error) {
	raw, ok := reply["next"]
	if !ok {
		return offset, fmt.Errorf("fabd %s carried no next", kind)
	}
	next, ok := NumIntOK(raw)
	if !ok || next < offset {
		return offset, fmt.Errorf("fabd %s carried invalid next %v (offset %d)", kind, raw, offset)
	}
	if !done && next <= offset {
		return offset, fmt.Errorf("fabd %s made no progress (offset %d, next %d)", kind, offset, next)
	}
	return next, nil
}

func callRetryingLog(b *Binding, req proto.Request) (map[string]any, error) {
	return CallRetrying(b, req, "")
}

// CallLog is one job.log page. fields["attempt"] names the attempt whose log is read; "" is the job's newest one. A fabd that
// does not know the field answers the newest one's log for it, so an answer that names no such attempt is an error.
func CallLog(b *Binding, fields map[string]any) (map[string]any, error) {
	asked := Str(fields["attempt"])
	if asked == "" {
		delete(fields, "attempt")
	}
	reply, err := CallRetrying(b, proto.Request{Op: "job.log", Fields: fields}, "")
	if err == nil && asked != "" && Str(reply["attempt"]) != asked {
		return nil, fmt.Errorf("fab job log: this fabd does not read an earlier attempt's log (--attempt %s)", asked)
	}
	return reply, err
}

// EarlierAttempts is the line that says a job ran before the attempt whose log was printed, with the ids that read those
// logs; "" for a job that did not, and of a fabd that does not say.
func EarlierAttempts(jobID string, reply map[string]any) string {
	var ids []string
	rows, _ := reply["earlier_attempts"].([]any)
	for _, id := range rows {
		ids = append(ids, Str(id))
	}
	if len(ids) == 0 {
		return ""
	}
	return fmt.Sprintf("this is the log of the last attempt of %s; the earlier ones: %s (fab job log %s --attempt %s)",
		jobID, strings.Join(ids, ", "), jobID, ids[len(ids)-1])
}

func pageJobLog(b *Binding, project, jobID string, offset int64, first map[string]any, node bool,
	call func(*Binding, proto.Request) (map[string]any, error), out io.Writer) (int64, int64, map[string]any, error) {
	kind := "job.log page"
	if node {
		kind = "job.log node page"
	}
	var wrote int64
	lastReply := first
	for {
		reply := first
		first = nil
		if reply == nil {
			fields := map[string]any{"project": project, "job": jobID, "offset": offset, "limit": logPageLimit}
			if node {
				fields["node"] = true
			}
			var err error
			reply, err = call(b, proto.Request{Op: "job.log", Fields: fields})
			if err != nil {
				return offset, wrote, lastReply, err
			}
			lastReply = reply
		}
		if node {
			if _, ok := NumIntOK(reply["size"]); !ok {
				return offset, wrote, lastReply, fmt.Errorf("the node gave no size for %s's log", jobID)
			}
		}
		data, err := B64Decode(Str(reply["text"]))
		if err != nil {
			return offset, wrote, lastReply, fmt.Errorf("fabd %s is not base64: %v", kind, err)
		}
		if len(data) > 0 {
			n, err := out.Write(data)
			wrote += int64(n)
			if err != nil {
				return offset, wrote, lastReply, err
			}
		}
		done := Truthy(reply["eof"]) || len(data) == 0
		nextOffset, err := nextLogOffset(reply, offset, done, kind)
		if err != nil {
			return offset, wrote, lastReply, err
		}
		offset = nextOffset
		if done {
			return offset, wrote, lastReply, nil
		}
	}
}

// PrintLog pages job.log until eof or an empty page, writing base64-decoded text raw to out: the log of the attempt named, or
// with "" the newest one's, and then errOut says which attempts the job had before it.
func PrintLog(b *Binding, project, jobID, attempt string, out, errOut io.Writer) error {
	call := func(b *Binding, req proto.Request) (map[string]any, error) {
		req.Fields["attempt"] = attempt
		return CallLog(b, req.Fields)
	}
	_, _, last, err := pageJobLog(b, project, jobID, 0, nil, false, call, out)
	if line := EarlierAttempts(jobID, last); err == nil && attempt == "" && line != "" {
		fmt.Fprintln(errOut, "fab: "+line)
	}
	return err
}

// PrintWholeLog prints the node's whole log when the stored copy is truncated, else the stored log.
func PrintWholeLog(b *Binding, project, jobID string, out, warn io.Writer) error {
	first, err := CallRetrying(b, proto.Request{Op: "job.log", Fields: map[string]any{
		"project": project, "job": jobID, "offset": 0, "limit": logPageLimit,
	}}, "")
	if err != nil {
		return err
	}
	total, hasTotal := NumIntOK(first["total"])
	stored, hasStored := NumIntOK(first["stored"])
	if hasTotal && hasStored && total > stored {
		_, whole, _, werr := pageJobLog(b, project, jobID, 0, nil, true, callRetryingLog, out)
		if werr == nil && whole > 0 {
			return nil
		}
		if whole > 0 {
			return werr
		}
		why := "it returned no bytes"
		if werr != nil {
			why = werr.Error()
		}
		fmt.Fprintf(warn, "fab: %s's stored log is its last %d of %d bytes and its node did not give the whole file (%s); "+
			"the first %d bytes are not printed\n", jobID, stored, total, why, total-stored)
	}
	_, _, _, err = pageJobLog(b, project, jobID, 0, first, false, callRetryingLog, out)
	return err
}

// ExitFor is client.py's exit_for: the job's own exit code is the client's.
func ExitFor(job map[string]any) int {
	switch Str(job["state"]) {
	case "SUCCEEDED":
		return 0
	case "FAILED":
		code, ok := NumIntOK(job["exit_code"])
		if ok && code >= 1 && code <= 255 {
			return int(code)
		}
		if !ok && Str(job["failure_class"]) == "infra" {
			return UnknownExit() // the infrastructure failed it before its command had an exit: no verdict
		}
		return 1
	case "CANCELLED":
		return 130
	}
	return UnknownExit()
}

func ExitFooter(job map[string]any) string {
	code, ok := NumIntOK(job["exit_code"])
	if !ok || int64(ExitFor(job)) != code {
		return ""
	}
	node := Str(job["node"])
	if node == "" {
		node = "fabd"
	}
	id := Str(job["job_id"])
	return fmt.Sprintf("fab: exit=%d  LOG: %s:fabd/%s  id=%s", code, node, id, id)
}

// LineEnd is a writer that remembers whether what passed through it ends a line, so a footer after a log that lacks
// its last newline starts its own.
type LineEnd struct {
	W    io.Writer
	Open bool
}

func (l *LineEnd) Write(p []byte) (int, error) {
	n, err := l.W.Write(p)
	if n > 0 {
		l.Open = p[n-1] != '\n'
	}
	return n, err
}

// UnknownExit returns FABD_EXIT_UNKNOWN when set to 1..255, else ExitUnknown (94).
func UnknownExit() int {
	raw, set := os.LookupEnv(UnknownExitEnv)
	if !set {
		return ExitUnknown
	}
	digits := len(raw) >= 1 && len(raw) <= 3
	for i := 0; i < len(raw); i++ {
		digits = digits && raw[i] >= '0' && raw[i] <= '9'
	}
	if n, err := strconv.Atoi(raw); digits && err == nil && n >= 1 && n <= 255 {
		return n
	}
	errLine("%s='%s' is not an exit from 1 to 255; this client's own %d stands", UnknownExitEnv, raw, ExitUnknown)
	return ExitUnknown
}

// B64Decode decodes standard base64 ignoring non-alphabet whitespace.
func B64Decode(s string) ([]byte, error) {
	var clean []byte
	for i := 0; i < len(s); i++ {
		c := s[i]
		if c >= 'A' && c <= 'Z' || c >= 'a' && c <= 'z' || c >= '0' && c <= '9' ||
			c == '+' || c == '/' || c == '=' {
			clean = append(clean, c)
		}
	}
	return base64.StdEncoding.DecodeString(string(clean))
}

// VerifiedLogPath returns a log path ONLY if the server reported one that actually exists
// (never fabricating `<node>:~/fab/logs/<job>.log` when a node stores logs under another root).
func VerifiedLogPath(doc, logReply map[string]any) string {
	for _, src := range []map[string]any{logReply, doc} {
		if src == nil {
			continue
		}
		p := Str(src["log_path"])
		if p == "" {
			continue
		}
		// Local filesystem path: verify it actually exists on disk before printing.
		if p[0] == '/' {
			if _, err := os.Stat(p); err != nil {
				continue
			}
		}
		return p
	}
	return ""
}

// LastLines writes the log's last n lines, read backwards in pages, for a tail whose one reply would not fit a frame.
// The same bytes as job.log's own `lines`: a line ends at its newline, and the log's last byte ends none before it.
func LastLines(b *Binding, project, jobID string, n int, out io.Writer) error {
	return LastLinesContext(context.Background(), b, project, jobID, n, out)
}

func LastLinesContext(ctx context.Context, b *Binding, project, jobID string, n int, out io.Writer) error {
	page := func(offset, limit int64) (map[string]any, []byte, error) {
		reply, err := CallRetryingContext(ctx, b, proto.Request{Op: "job.log", Fields: map[string]any{
			"project": project, "job": jobID, "offset": offset, "limit": limit,
		}}, "")
		if err != nil {
			return nil, nil, err
		}
		data, err := B64Decode(Str(reply["text"]))
		if err != nil {
			return nil, nil, fmt.Errorf("fabd job.log page is not base64: %v", err)
		}
		return reply, data, nil
	}
	reply, _, err := page(0, 0)
	if err != nil {
		return err
	}
	total, ok := NumIntOK(reply["total"])
	if !ok {
		return fmt.Errorf("fabd job.log page carried no total")
	}
	var pages [][]byte // the newest first
	for end, seen := total, 0; end > 0 && seen < n; {
		start := max(0, end-logPageLimit)
		var data []byte
		for start+int64(len(data)) < end { // fabd's own page may be smaller than asked
			_, more, err := page(start+int64(len(data)), end-start-int64(len(data)))
			if err != nil {
				return err
			}
			if len(more) == 0 {
				return fmt.Errorf("fabd job.log ended at byte %d of %d", start+int64(len(data)), total)
			}
			data = append(data, more...)
		}
		for i := len(data) - 1; i >= 0; i-- {
			if data[i] != '\n' || start+int64(i) == total-1 {
				continue
			}
			if seen++; seen == n {
				data = data[i+1:]
				break
			}
		}
		pages, end = append(pages, data), start
	}
	for i := len(pages) - 1; i >= 0; i-- {
		if _, err := out.Write(pages[i]); err != nil {
			return err
		}
	}
	return nil
}

func hungTestNames(text []byte) string {
	var running []string
	for _, line := range strings.Split(string(text), "\n") {
		name, state := standingTestLine(line)
		switch state {
		case lineRunning:
			if !slices.Contains(running, name) {
				running = append(running, name)
			}
		case lineEnded:
			running = slices.DeleteFunc(running, func(kept string) bool { return kept == name })
		}
	}
	if len(running) == 0 {
		return ""
	}
	return running[len(running)-1]
}

// testLine says what one line of cargo's test output does to the test it names: lineSilent is about no test,
// lineRunning leaves it running, lineEnded gives it its verdict.
type testLine int

const (
	lineSilent testLine = iota
	lineRunning
	lineEnded
)

// standingTestLine reads one line of cargo's test output the way the node side already does
// (rust/crates/fleetd-fab/src/engine.rs standing_test_name). libtest writes two shapes
// (library/test/src/formatters/pretty.rs): `test <name> ... ` with nothing after the `...` as a test starts — but only
// single-threaded, write_result printing it only when !is_multithreaded — and at 60 s the watchdog's
// `test <name> has been running for over N seconds` (TEST_WARN_TIMEOUT_S), which is the only shape a parallel run
// leaves. So a suite that hangs in parallel names its hung test by the second one alone.
func standingTestLine(line string) (string, testLine) {
	rest, ok := strings.CutPrefix(strings.TrimSpace(line), "test ")
	if !ok {
		return "", lineSilent
	}
	if name, _, found := strings.Cut(rest, " has been running for over "); found {
		return strings.TrimSpace(name), lineRunning
	}
	name, after, found := strings.Cut(rest, "...")
	if !found {
		return "", lineSilent // `test result: ok. ...` and the rest name no test
	}
	name = strings.TrimSpace(name)
	if name == "" {
		return "", lineSilent
	}
	if strings.TrimSpace(after) == "" {
		return name, lineRunning // started, no verdict yet
	}
	return name, lineEnded
}

// readJob is the job's record now, across a restart of fabd.
func readJob(b *Binding, project, jobID string) (map[string]any, error) {
	reply, err := CallFollowing(b, proto.Request{Op: "job.get", Fields: map[string]any{
		"project": project, "job": jobID,
	}})
	if err != nil {
		return nil, err
	}
	doc, ok := reply["job"].(map[string]any)
	if !ok {
		return nil, fmt.Errorf("fab: job.get reply carried no job")
	}
	return doc, checkJobIdentity("job.get", jobID, doc)
}

// Tail prints the last lines of a job's log, or with none asked its whole log, followed to the job's end (FollowLog).
func Tail(b *Binding, project, jobID string, lines int, hasLines bool, out, errOut io.Writer) (int, error) {
	if hasLines && lines < 0 {
		return 0, fmt.Errorf("fab: --lines must be non-negative (got %d)", lines)
	}
	if project == "" {
		project = b.Project
	}
	if !hasLines {
		return FollowLog(b, project, jobID, 0, out, errOut)
	}
	doc, err := readJob(b, project, jobID)
	if err != nil {
		return 0, err
	}
	page, err := CallFollowing(b, proto.Request{Op: "job.log", Fields: map[string]any{
		"project": project, "job": jobID, "lines": lines,
	}})
	var refused *Refused
	if errors.As(err, &refused) && refused.Code == "TOO_LARGE" {
		err = LastLines(b, project, jobID, lines, out)
	}
	if err != nil {
		return 0, err
	}
	data, err := B64Decode(Str(page["text"]))
	if err != nil {
		return 0, fmt.Errorf("fab: job.log lines page is not base64: %v", err)
	}
	if len(data) > 0 {
		if _, err := out.Write(data); err != nil {
			return 0, err
		}
	}
	if p := VerifiedLogPath(doc, page); p != "" && errOut != nil {
		fmt.Fprintf(errOut, "fab: log %s\n", p)
	}
	return 0, nil
}

// FollowLog writes a job's log to out from byte offset on, as it grows, until the job ends, and answers the job's exit. It
// is one stream for as long as the job runs: fabd answers each read once there are bytes past the offset or the job
// ended, and a stream that is lost is opened again from the byte reached. What is not the job's own output goes to
// errOut: a log that cannot be read now, and an attempt that began again, whose log is written from its start.
func FollowLog(b *Binding, project, jobID string, offset int64, out, errOut io.Writer) (int, error) {
	if project == "" {
		project = b.Project
	}
	waits, end := FollowScope(b, project)
	defer end()
	if waits.waitMux == nil {
		return pageFollow(b, waits, project, jobID, offset, out, errOut)
	}
	say := func(format string, args ...any) {
		if errOut != nil {
			fmt.Fprintf(errOut, "fab: "+format+"\n", args...)
		}
	}
	attempt, unread, answered := "", false, false
	for {
		reply, err := CallFollowing(waits, proto.Request{Op: "job.log", Fields: map[string]any{
			"project": project, "job": jobID, "offset": offset, "attempt": attempt, "unread": unread, "wait_ms": waitTimeoutMS,
		}})
		var refused *Refused
		if errors.Is(err, errNoLogWait) || errors.As(err, &refused) && (refused.Code == codeNoLogWait || !answered && refused.Code == "NOT_FOUND") {
			// An older fabd, or a log that is not in its results: the paged read finds it, or says where it went.
			return pageFollow(b, waits, project, jobID, offset, out, errOut)
		}
		if err != nil {
			return 0, err
		}
		answered = true
		if now := Str(reply["attempt"]); now != "" {
			if attempt != "" && now != attempt {
				say("%s began again as %s; its log follows from the start", jobID, now)
				offset = 0
			}
			attempt = now
		}
		data, err := B64Decode(Str(reply["text"]))
		if err != nil {
			return 0, fmt.Errorf("fabd job.log answer is not base64: %v", err)
		}
		if len(data) > 0 {
			if _, err := out.Write(data); err != nil {
				return 0, err
			}
		}
		if offset, err = nextLogOffset(reply, offset, true, "job.log answer"); err != nil {
			return 0, err
		}
		why := Str(reply["unread"])
		if why != "" && !unread {
			say("the log of %s cannot be read now: %s; following on from byte %d", jobID, why, offset)
		} else if why == "" && unread {
			say("the log of %s is read again", jobID)
		}
		unread = why != ""
		if Str(reply["state"]) == "UNKNOWN" && len(data) == 0 {
			return pageFollow(b, waits, project, jobID, offset, out, errOut) // it says what is known of it and ends
		}
		if Truthy(reply["ended"]) {
			doc, ok := reply["job"].(map[string]any)
			if !ok {
				return 0, fmt.Errorf("fabd job.log end carried no job")
			}
			if err := checkJobIdentity("job.log", jobID, doc); err != nil {
				return 0, err
			}
			return logEnd(doc, reply, say), nil
		}
	}
}

func logEnd(doc, reply map[string]any, say func(string, ...any)) int {
	if p := VerifiedLogPath(doc, reply); p != "" {
		say("log %s", p)
	}
	if line := EarlierAttempts(Str(doc["job_id"]), reply); line != "" {
		say("%s", line)
	}
	how := strings.ToLower(PyStr(doc["state"]))
	if code, ok := NumIntOK(doc["exit_code"]); ok {
		how = fmt.Sprintf("exit %d", code)
	}
	say("%s finished, %s", Str(doc["job_id"]), how)
	return ExitFor(doc)
}

// pageFollow is FollowLog against a fabd that holds no log reads: a page of the log after each wait on the job.
func pageFollow(b, waits *Binding, project, jobID string, offset int64, out, errOut io.Writer) (int, error) {
	doc, err := readJob(b, project, jobID)
	if err != nil {
		return 0, err
	}
	offset, _, lastReply, err := pageJobLog(b, project, jobID, offset, nil, false, CallFollowing, out)
	if err != nil {
		return 0, err
	}
	var seen any
	for !Truthy(doc["terminal"]) {
		reply, err := CallFollowing(waits, proto.Request{Op: "job.wait", Fields: map[string]any{
			"project": project, "job": jobID, "seen_revision": seen, "timeout_ms": pageWaitMS,
		}})
		if err != nil {
			return 0, err
		}
		jdoc, revision, err := waitJobDoc(jobID, reply)
		if err != nil {
			return 0, err
		}
		seen, doc = revision, jdoc
		if offset, _, lastReply, err = pageJobLog(b, project, jobID, offset, nil, false, CallFollowing, out); err != nil {
			return 0, err
		}
		if Str(doc["state"]) == "UNKNOWN" {
			break
		}
	}
	return logEnd(doc, lastReply, func(format string, args ...any) {
		if errOut != nil {
			fmt.Fprintf(errOut, "fab: "+format+"\n", args...)
		}
	}), nil
}

func quietNote(note string, quiet bool) string {
	if !quiet || !strings.HasPrefix(note, "no cores named:") {
		return note
	}
	_, rest, _ := strings.Cut(note, "--cores N asks for more")
	return strings.TrimPrefix(rest, "; ")
}
