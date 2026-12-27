package fabd

import (
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"os"
	"sort"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// logPageLimit is _print_log's page size: 1 << 20.
const logPageLimit = 1 << 20

// waitTimeoutMS is follow's job.wait timeout_ms — the server clamps it to
// policy wait.max_ms; the client always asks for 30 s.
const waitTimeoutMS = 30000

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
// Missing metadata from an older server stays unknown.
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
	reason := "placement reason unknown (not yet reported)"
	if Truthy(doc["reason"]) {
		reason = PyStr(doc["reason"])
	}
	if Truthy(queue["waiting_on"]) {
		reason = "waiting on the caller: " + PyStr(queue["waiting_on"]) + "; " + reason
	}
	return reason + "; " + waited + "; " + retry + "; placement ETA unknown"
}

func CallerWaitsLine(reply map[string]any) string {
	waits, _ := reply["caller_waits"].(map[string]any)
	if NumInt(waits["jobs"]) == 0 {
		return ""
	}
	return fmt.Sprintf("CALLER-HELD %d queued job(s) wait on a --host pin or FAB_EXCLUDE_HOSTS; oldest %ds",
		NumInt(waits["jobs"]), NumInt(waits["oldest_s"]))
}

func GcClassLines(node map[string]any) []string {
	host := PyStr(node["host"])
	gc, hasGc := node["gc"].(map[string]any)
	if !hasGc && node["gc"] == nil && PyStr(node["executor"]) == "local" {
		// The local executor owns no hot store and so has no gc duty: no line, as a site's own gc read draws it.
		return nil
	}
	classes, _ := gc["last_gc_classes"].(map[string]any)
	if len(classes) == 0 {
		return []string{fmt.Sprintf("  %s gc classes: UNKNOWN (no per-class reading in its last pass)", host)}
	}
	names := make([]string, 0, len(classes))
	for name := range classes {
		names = append(names, name)
	}
	sort.Strings(names)
	parts := make([]string, 0, len(names))
	for _, name := range names {
		row, _ := classes[name].([]any)
		freed, trees := "-", "-"
		if len(row) > 0 && row[0] != nil {
			freed = fmt.Sprintf("%d bytes", NumInt(row[0]))
		}
		if len(row) > 1 && row[1] != nil {
			trees = fmt.Sprintf("%d", NumInt(row[1]))
		}
		parts = append(parts, fmt.Sprintf("%s %s in %s tree(s)", name, freed, trees))
	}
	return []string{fmt.Sprintf("  %s gc classes: %s", host, strings.Join(parts, "; "))}
}

func ShareLines(reply map[string]any) []string {
	shares, _ := reply["shares"].(map[string]any)
	projects, _ := shares["projects"].([]any)
	if len(projects) == 0 && !Truthy(shares["alarm"]) {
		return nil
	}
	out := []string{fmt.Sprintf("SHARES of a %s-core pool (fab.shares weights; a project past fab.share_alarm_min %d min"+
		" while another holds over twice its share raises SHARE-ALARM)", gNum(shares["pool_cores"]), NumInt(shares["alarm_min"]))}
	for _, rowAny := range projects {
		row, _ := rowAny.(map[string]any)
		oldest := "-"
		if row["oldest_wait_s"] != nil {
			oldest = fmt.Sprintf("%ds", NumInt(row["oldest_wait_s"]))
		}
		out = append(out, fmt.Sprintf("  %-20s weight %d in use %s cores, waiting %s cores (%d jobs), oldest wait %s, share %s",
			PyStr(row["name"]), NumInt(row["weight"]), gNum(row["cores_in_use"]), gNum(row["cores_waiting"]),
			NumInt(row["jobs_waiting"]), oldest, gNum(row["share_cores"])))
	}
	if Truthy(shares["alarm"]) {
		out = append(out, PyStr(shares["alarm"]))
	}
	return out
}

func SizeLines(reply map[string]any) []string {
	rows, _ := reply["sizes"].([]any)
	left, _ := reply["sizes_unmetered"].(map[string]any)
	if len(rows) == 0 && NumInt(left["kinds"]) == 0 {
		return nil
	}
	out := []string{"SIZES (job kinds asking past fab.learn_factor times their use; fab.learn_clamp sizes them by it)"}
	for _, rowAny := range rows {
		row, _ := rowAny.(map[string]any)
		out = append(out, fmt.Sprintf("  %s: asks %d, used %s over %d runs: useful max %d (kind %s)", PyStr(row["label"]),
			NumInt(row["asks"]), gNum(row["used"]), NumInt(row["runs"]), NumInt(row["useful"]), PyStr(row["kind"])))
	}
	if NumInt(left["kinds"]) > 0 {
		var why []string
		marks, _ := left["why"].([]any)
		for _, w := range marks {
			why = append(why, PyStr(w))
		}
		text := strings.Join(why, "; ")
		if text == "" {
			text = "unmetered"
		}
		out = append(out, fmt.Sprintf("  %d kinds (%d runs) left out: unmetered (%s); "+
			"sized by use again after fab.learn_samples covered runs in a row",
			NumInt(left["kinds"]), NumInt(left["runs"]), text))
	}
	return out
}

// gNum is Python's "%g" of a reply number: 58 for 58.0, 0 for none.
func gNum(v any) string {
	var f float64
	switch t := v.(type) {
	case float64:
		f = t
	case int:
		f = float64(t)
	case int64:
		f = float64(t)
	default:
		if n, ok := v.(interface{ Float64() (float64, error) }); ok {
			f, _ = n.Float64()
		}
	}
	return strconv.FormatFloat(f, 'g', 6, 64)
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

// numFloat reads a maybe-float reply field: job.wait's busy.cores is a json.Number on the wire and a float64 in
// tests that build docs by hand.
func numFloat(v any) (float64, bool) {
	switch n := v.(type) {
	case json.Number:
		f, err := n.Float64()
		return f, err == nil
	case float64:
		return n, true
	case int:
		return float64(n), true
	case int64:
		return float64(n), true
	}
	return 0, false
}

// busyCores is the job doc's busy.cores: what a live job uses now, over its busy window (server.rs's
// job_doc_with_snapshot). Absent before two readings — never a zero nobody measured.
func busyCores(job map[string]any) (float64, bool) {
	busy, ok := job["busy"].(map[string]any)
	if !ok {
		return 0, false
	}
	return numFloat(busy["cores"])
}

// silentSays is a follow's "no news" voice: once per every it says one line with the core-seconds the job's
// busy readings counted since the last word (a state line, a note, or the silent line itself), so a job that is
// slow and one that is stuck differ while neither says anything.
type silentSays struct {
	every  time.Duration
	newsAt time.Time
	coreS  float64 // core-seconds counted over every doc the follow read
	atWord float64 // coreS the last time a word was said
	read   bool    // a busy reading was counted since the last word
	prevAt time.Time
	seen   bool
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

// word says the silent line once and re-arms: the next one comes another every later. It speaks of fab's state
// lines, not of the job's log, which it never reads, and with no reading its CPU is not known, never 0.
func (s *silentSays) word(jobID string, now time.Time) {
	used := "its CPU use is not known"
	if s.read {
		used = fmt.Sprintf("%.1f core-s used since the last word", s.coreS-s.atWord)
	}
	errLine("job %s: still running, no change of state for %s; %s", jobID, s.every, used)
	s.newsAt, s.atWord, s.read = now, s.coreS, false
}

// Follow is client.py's follow(): the job.wait long-poll loop — waits are
// events on the socket, never a get+sleep. It returns the terminal (or
// UNKNOWN) job doc; stderr gets one line per state/revision change unless
// quiet, plus the UNKNOWN hint. job["revision"], job["state"], job["node"]
// and job["terminal"] are direct indexes in client.py — a missing one is
// the KeyError that exits 1, so each is checked here.
func Follow(b *Binding, project, jobID string, quiet bool) (map[string]any, error) {
	return FollowSeeing(b, project, jobID, quiet, nil)
}

// FollowSeeing is Follow that hands each job doc it reads to see (client.py's
// follow(..., see=)), before the terminal check; nil sees nothing.
func FollowSeeing(b *Binding, project, jobID string, quiet bool, see func(map[string]any)) (map[string]any, error) {
	return FollowSeeingVia(b, project, jobID, quiet, see, CallFollowing)
}

// WaitDeadline is the answer of a deadline-bound follow that ended with its job still running: the last job doc read,
// the follow ends on the deadline, never a 30 s job.wait window past it. The caller (`fab job wait --timeout`) says
// its one line from this and exits 124.
type WaitDeadline struct{ Job map[string]any }

func (e *WaitDeadline) Error() string {
	return "fab: the wait ended on its timeout with the job still running"
}

// FollowDeadline is Follow with a deadline: the follow ends there with *WaitDeadline when the job still runs at the
// deadline. A job that ends first still returns its terminal doc, nil error; a zero deadline never ends the follow.
func FollowDeadline(b *Binding, project, jobID string, quiet bool, deadline time.Time) (map[string]any, error) {
	return followVia(b, project, jobID, quiet, nil, CallFollowing, deadline)
}

// FollowSeeingVia follows with a caller-supplied wait transport. Job rendering
// and the last seen revision remain owned by the follower.
//
// Every job.wait of one follow rides one job.wait.mux stream (FollowScope): one gateway channel, so one ssh client
// and one forced door bridge, for the whole job rather than one per revision.
func FollowSeeingVia(b *Binding, project, jobID string, quiet bool, see func(map[string]any), wait func(*Binding, proto.Request) (map[string]any, error)) (map[string]any, error) {
	return followVia(b, project, jobID, quiet, see, wait, time.Time{})
}

func followVia(b *Binding, project, jobID string, quiet bool, see func(map[string]any), wait func(*Binding, proto.Request) (map[string]any, error), deadline time.Time) (map[string]any, error) {
	return followViaEvery(b, project, jobID, quiet, see, wait, deadline, silentJobEvery(b))
}

func followViaEvery(b *Binding, project, jobID string, quiet bool, see func(map[string]any), wait func(*Binding, proto.Request) (map[string]any, error), deadline time.Time, every time.Duration) (map[string]any, error) {
	b, end := FollowScope(b, project)
	defer end()
	silent := newSilentSays(every)
	var seen any // nil sends "seen_revision":null, as client.py does
	var lastLine, saidNote, saidOverrun string
	for {
		// A deadline-bound follow asks each job.wait at most what is left of the deadline, so the wait ends on the
		// deadline itself; the floor keeps a past-deadline poll one window, which the check below ends at once.
		waitMS := int64(waitTimeoutMS)
		if !deadline.IsZero() {
			if left := time.Until(deadline).Milliseconds(); left < waitMS {
				waitMS = left
				if waitMS < 1 {
					waitMS = 1
				}
			}
		}
		reply, err := wait(b, proto.Request{Op: "job.wait", Fields: map[string]any{
			"project": project, "job": jobID, "seen_revision": seen, "timeout_ms": waitMS,
		}})
		if err != nil {
			return nil, err
		}
		job, ok := reply["job"].(map[string]any)
		if !ok {
			return nil, fmt.Errorf("fabd job.wait reply carried no job object")
		}
		if Str(job["job_id"]) != jobID {
			return nil, foreignRecord(jobID, job["job_id"])
		}
		revision, ok := job["revision"]
		if !ok {
			return nil, fmt.Errorf("fabd job.wait job carried no revision")
		}
		seen = revision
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
		// "%s %s%s%s" % (state, node or "-", " "+phase if phase else "",
		// " ("+reason+")" if reason else "") — node/phase/reason read with
		// truthiness, so null, "" and 0 all fall to the bare form.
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
		// The node it started on is not the one pinned (or it ran on an excluded one): one line, quiet or not, said
		// before the state line that names the node, so the first line naming a node is the one saying it is not the
		// pin (client.py's follow).
		// fabd moved it off a node it overran (engine.Engine._overrun_move): one line, quiet or not (client.py's follow).
		noteNews := false
		if note := Str(job["overrun_note"]); note != "" && note != saidOverrun {
			errLine("job %s: %s", jobID, note)
			saidOverrun = note
			noteNews = true
		}
		if note := Str(job["placement_note"]); note != "" && note != saidNote {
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
		// A job that ends first still returns above; the deadline ends a follow whose job still runs.
		if !deadline.IsZero() && !time.Now().Before(deadline) {
			return job, &WaitDeadline{Job: job}
		}
		now := time.Now()
		silent.observe(job, now, changed || noteNews)
		if silent.due(now) {
			silent.word(jobID, now)
		}
	}
}

func foreignRecord(asked string, named any) *Unreachable {
	got := "a record with no job id"
	if id := Str(named); id != "" {
		got = id + "'s record"
	}
	return &Unreachable{Msg: fmt.Sprintf("job.wait %s: fabd answered with %s, not this job's; %s's outcome is UNKNOWN"+
		" to this client, and `fab job wait %s` follows it again", asked, got, asked, asked)}
}

// PrintLog is _print_log: page job.log until eof or an empty page, writing
// each page's base64-decoded text RAW to out — the job's own bytes, never
// re-encoded.
func PrintLog(b *Binding, project, jobID string, out io.Writer) error {
	var offset int64
	for {
		reply, err := CallRetrying(b, proto.Request{Op: "job.log", Fields: map[string]any{
			"project": project, "job": jobID, "offset": offset, "limit": logPageLimit,
		}}, "")
		if err != nil {
			return err
		}
		data, err := B64Decode(Str(reply["text"]))
		if err != nil {
			return fmt.Errorf("fabd job.log page is not base64: %v", err)
		}
		if len(data) > 0 {
			if _, err := out.Write(data); err != nil {
				return err
			}
		}
		// page["next"] is a direct index in _print_log: a missing one is
		// the KeyError that exits 1, never a silent offset reset.
		next, ok := reply["next"]
		if !ok {
			return fmt.Errorf("fabd job.log page carried no next")
		}
		offset = NumInt(next)
		// page.get("eof") is a truthiness read, like `or not data`.
		if Truthy(reply["eof"]) || len(data) == 0 {
			return nil
		}
	}
}

// PrintWholeLog is PrintLog for a caller that reads the job's output as its result (`fab test` after its follow,
// and a cancellation's settlement): fabd stores only the last log.tail_bytes of a finished job, so when the stored
// copy is short of the log's total the whole file is paged from the job's node (job.log node:true) instead. When
// the node no longer answers for the file, the stored copy is printed and warn names the bytes it lacks, so a
// reader never takes a cut log for a whole one.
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
		whole, werr := printNodeFile(b, project, jobID, out)
		if werr == nil && whole > 0 {
			return nil
		}
		if whole > 0 {
			return werr // part of the node's file is already written: never splice the stored tail after it
		}
		why := "it returned no bytes"
		if werr != nil {
			why = werr.Error()
		}
		fmt.Fprintf(warn, "fab: %s's stored log is its last %d of %d bytes and its node did not give the whole file (%s); "+
			"the first %d bytes are not printed\n", jobID, stored, total, why, total-stored)
	}
	return pageLog(b, project, jobID, first, out)
}

// printNodeFile pages the log file on the job's node from byte 0 to its end, and returns the bytes it wrote.
func printNodeFile(b *Binding, project, jobID string, out io.Writer) (int64, error) {
	var offset, wrote int64
	for {
		reply, err := CallRetrying(b, proto.Request{Op: "job.log", Fields: map[string]any{
			"project": project, "job": jobID, "offset": offset, "limit": logPageLimit, "node": true,
		}}, "")
		if err != nil {
			return wrote, err
		}
		if _, ok := NumIntOK(reply["size"]); !ok {
			return wrote, fmt.Errorf("the node gave no size for %s's log", jobID)
		}
		data, err := B64Decode(Str(reply["text"]))
		if err != nil {
			return wrote, fmt.Errorf("fabd job.log node page is not base64: %v", err)
		}
		if len(data) > 0 {
			n, err := out.Write(data)
			wrote += int64(n)
			if err != nil {
				return wrote, err
			}
		}
		next, ok := reply["next"]
		if !ok {
			return wrote, fmt.Errorf("fabd job.log node page carried no next")
		}
		offset = NumInt(next)
		if Truthy(reply["eof"]) || len(data) == 0 {
			return wrote, nil
		}
	}
}

// pageLog writes the stored-log page `first` already read, then pages on from its next as PrintLog does.
func pageLog(b *Binding, project, jobID string, first map[string]any, out io.Writer) error {
	reply := first
	for {
		data, err := B64Decode(Str(reply["text"]))
		if err != nil {
			return fmt.Errorf("fabd job.log page is not base64: %v", err)
		}
		if len(data) > 0 {
			if _, err := out.Write(data); err != nil {
				return err
			}
		}
		next, ok := reply["next"]
		if !ok {
			return fmt.Errorf("fabd job.log page carried no next")
		}
		if Truthy(reply["eof"]) || len(data) == 0 {
			return nil
		}
		reply, err = CallRetrying(b, proto.Request{Op: "job.log", Fields: map[string]any{
			"project": project, "job": jobID, "offset": NumInt(next), "limit": logPageLimit,
		}}, "")
		if err != nil {
			return err
		}
	}
}

// ExitFor is client.py's exit_for: the job's own exit code is the client's.
// FAILED with a null or 0 exit_code exits 1; anything non-terminal is 94, and
// so is a job the infrastructure failed before its command had an exit.
func ExitFor(job map[string]any) int {
	switch Str(job["state"]) {
	case "SUCCEEDED":
		return 0
	case "FAILED":
		if code, ok := NumIntOK(job["exit_code"]); ok && code != 0 {
			return int(code)
		} else if !ok && Str(job["failure_class"]) == "infra" {
			return UnknownExit()
		}
		return 1
	case "CANCELLED":
		return 130
	}
	return UnknownExit()
}

const (
	DialectEnv     = "FABD_DIALECT"
	UnknownExitEnv = "FABD_EXIT_UNKNOWN"
)

// RunnerDialect is client.py's runner_dialect.
func RunnerDialect() bool { return os.Getenv(DialectEnv) == "runner" }

// UnknownExit is client.py's unknown_exit: FABD_EXIT_UNKNOWN when the hop
// set one (1-255), else ExitUnknown; a value out of that range is said and
// this client's own stands.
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

// LostFooter is client.py's lost_footer: the old runner's last line for a
// job whose result it could not read, "fab: exit=90  LOG: ...  id=JOB"; the
// old readers withdraw that job by its id and ask again.
func LostFooter(jobID, node string) string {
	if node == "" {
		node = "fabd"
	}
	return fmt.Sprintf("fab: exit=%d  LOG: %s:fabd/%s  id=%s", UnknownExit(), node, jobID, jobID)
}

// runnerLabel is client.py's RUNNER_LABEL: CANCEL_REQUESTED stays RUNNING for the old readers (still live on its
// node), and RunnerRow's reason says CANCELLING.
var runnerLabel = map[string]string{"ACCEPTED": "QUEUED-SLOT", "DISPATCHED": "QUEUED-SLOT", "RUNNING": "RUNNING",
	"CANCEL_REQUESTED": "RUNNING", "UNKNOWN": "UNKNOWN"}

// RunnerRow is client.py's runner_row: `fab status --job` for a job with no
// exit record in the old runner's in-flight shape, "LABEL priority=P ID
// (pgid N) — REASON"; fabd has no pgid on a job.
func RunnerRow(doc map[string]any) string {
	state := PyStr(doc["state"])
	label, ok := runnerLabel[state]
	if !ok {
		label = state
	}
	reason := strings.ToLower(state)
	if r, ok := doc["reason"]; ok && Truthy(r) {
		reason = PyStr(r)
	}
	if state == "CANCEL_REQUESTED" {
		if r, ok := doc["reason"]; ok && Truthy(r) {
			reason = "CANCELLING: " + PyStr(r)
		} else {
			reason = "CANCELLING"
		}
	}
	if state == "ACCEPTED" {
		reason = QueueSummary(doc)
	}
	return fmt.Sprintf("%s priority=%s %s (pgid 0) \u2014 %s", label, runnerPriority(doc), PyStr(doc["job_id"]), reason)
}

func runnerPriority(doc map[string]any) string {
	if priority := doc["priority"]; Truthy(priority) {
		return PyStr(priority)
	}
	return "-"
}

// RunnerLines is client.py's RunnerLines: what the old runner printed on
// stdout while it followed a job, said from fabd's record — the banner once
// the job has a node, `fab-run: JOB sha=TIP`, a MOVED line if fabd places it
// again, and the admission line once it runs.
type RunnerLines struct {
	JobID, Tip, Node string
	Admitted         bool
	W                io.Writer
}

// See is RunnerLines.see.
func (r *RunnerLines) See(job map[string]any) {
	node := ""
	if Truthy(job["node"]) {
		node = PyStr(job["node"])
	}
	if node != "" && node != r.Node {
		if r.Node == "" {
			fmt.Fprintf(r.W, "fab: id=%s  LOG: fab job log %s  (it runs on %s; reattach: fab tail %s %s; stop: fab kill %s %s)\n",
				r.JobID, r.JobID, node, node, r.JobID, node, r.JobID)
			fmt.Fprintf(r.W, "fab-run: %s sha=%s\n", r.JobID, r.Tip)
		} else {
			fmt.Fprintf(r.W, "fab: id=%s  MOVED %s -> %s  LOG: fab job log %s  (reattach: fab tail %s %s)\n",
				r.JobID, r.Node, node, r.JobID, node, r.JobID)
		}
		r.Node = node
	}
	if r.Node != "" && !r.Admitted && Str(job["state"]) == "RUNNING" {
		cores := int64(1)
		if g, ok := NumIntOK(job["grant"]); ok && g > 0 {
			cores = g
		}
		fmt.Fprintf(r.W, "fab-run: node admission acquired (priority=%s policy=fabd slots=- cores=%d)\n", runnerPriority(job), cores)
		r.Admitted = true
	}
}

// ExitFooter is client.py's exit_footer: the `fab test` exit line "fab: exit=N LOG: NODE:fabd/JOB id=JOB", or ""
// when the job names no command exit. It is the old runner's last stdout line, and the old release's readers bind
// a command's own exit to it alone, never to the client's exit code, which also carries the client's refusals: its
// landfast reads `^fab: exit=(-?\d+)\s+LOG: ` and calls a run with no such line UNKNOWN. Printed only when the
// record's exit_code is the exit this client returns, so a job lost without one stays UNKNOWN.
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

// LineEnd is a writer that remembers whether what passed through it ends a
// line, so a footer after a log that lacks its last newline starts its own.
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

// B64Decode is base64.b64decode's default mode: characters outside the
// standard alphabet are discarded before decoding, so a stray newline in a
// page's text does not fail where Python's would not. Bad padding still
// fails, as binascii.Error does in client.py.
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

func quietNote(note string, quiet bool) string {
	if !quiet || !strings.HasPrefix(note, "no cores named:") {
		return note
	}
	_, rest, _ := strings.Cut(note, "--cores N asks for more")
	return strings.TrimPrefix(rest, "; ")
}
