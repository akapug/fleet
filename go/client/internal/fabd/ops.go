package fabd

import (
	"errors"
	"fmt"
	"math"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// TestResources converts human CLI resource strings into fabd's exact numeric wire keys
// (cpu_millicores, memory_bytes, scratch_bytes, wall_ms). Copied from cmd/fabc/main.go.
func TestResources(cores, memory, scratch, wall string) (map[string]any, error) {
	resources := map[string]any{}
	for _, spec := range []struct {
		key, flag, value string
		mult             float64
	}{
		{"cpu_millicores", "--cores", cores, 1000},
		{"memory_bytes", "--memory-gb", memory, 1 << 30},
		{"scratch_bytes", "--scratch-gb", scratch, 1 << 30},
		{"wall_ms", "--wall-min", wall, 60000},
	} {
		if spec.value == "" {
			continue
		}
		f, err := strconv.ParseFloat(strings.TrimSpace(spec.value), 64)
		if err != nil {
			return nil, errors.New("fab: " + spec.flag + " is not a number")
		}
		if math.IsNaN(f) || math.IsInf(f, 0) {
			return nil, errors.New("fab: " + spec.flag + " is not finite")
		}
		if f <= 0 {
			return nil, errors.New("fab: " + spec.flag + " must be positive")
		}
		scaled := f * spec.mult
		if math.IsInf(scaled, 0) || scaled >= float64(uint64(1)<<63) {
			return nil, errors.New("fab: " + spec.flag + " is too large")
		}
		n := int64(scaled)
		if n <= 0 {
			return nil, errors.New("fab: " + spec.flag + " must be positive")
		}
		resources[spec.key] = n
	}
	if len(resources) == 0 {
		return nil, nil
	}
	return resources, nil
}

// CoresRange reads --cores as (least, most): "N" is (0, "N"), "MIN:MAX" is (MIN, "MAX"), and "" passes through
// (client.py cores_range). MIN is the hard admission floor fabd holds the job
// unstarted below (resources.cpu_min_millicores); MAX is the ask it grows into.
func CoresRange(word string) (int, string, error) {
	low, high, ranged := strings.Cut(word, ":")
	if !ranged {
		return 0, word, nil
	}
	lo, lerr := strconv.Atoi(low)
	hi, herr := strconv.Atoi(high)
	if lerr != nil || herr != nil || lo < 1 || lo > hi {
		return 0, "", fmt.Errorf("fab: --cores MIN:MAX needs whole numbers with 1 <= MIN <= MAX (got %q)", word)
	}
	return lo, high, nil
}

// MinCoreSpeedMilli is computeoptions.py speed: --min-core-speed (or FAB_MIN_CORE_SPEED) as the integer thousandths
// placement.min_core_speed_milli carries, since fabd's canonical request forms forbid floats. A positive decimal with at
// most three places.
func MinCoreSpeedMilli(value string) (int64, error) {
	const why = "fab: --min-core-speed / FAB_MIN_CORE_SPEED needs a positive decimal with at most 3 places"
	whole, fraction, dotted := strings.Cut(value, ".")
	nonDigit := func(r rune) bool { return r < '0' || r > '9' }
	if whole == "" || (dotted && (fraction == "" || len(fraction) > 3)) || (len(whole) > 1 && whole[0] == '0') ||
		strings.IndexFunc(whole, nonDigit) >= 0 || strings.IndexFunc(fraction, nonDigit) >= 0 {
		return 0, errors.New(why)
	}
	w, err := strconv.ParseInt(whole, 10, 64)
	if err != nil || w > (math.MaxInt64-999)/1000 {
		return 0, errors.New("fab: --min-core-speed / FAB_MIN_CORE_SPEED needs positive signed-64 integer thousandths")
	}
	f, _ := strconv.ParseInt((fraction + "000")[:3], 10, 64)
	milli := w*1000 + f
	if milli <= 0 {
		return 0, errors.New(why)
	}
	return milli, nil
}

// SubmitRetrying submits job.submit, dropping optional hints if an older fabd refuses UNKNOWN_FIELD.
func SubmitRetrying(b *Binding, fields map[string]any, key string) (map[string]any, error) {
	reply, err := CallRetrying(b, proto.Request{Op: "job.submit", Fields: fields}, key)
	var ref *Refused
	if err == nil || !errors.As(err, &ref) || ref.Code != "UNKNOWN_FIELD" {
		return reply, err
	}
	var dropped []string
	for _, word := range strings.Split(ref.Detail, ",") {
		if (word == "attached" && fields["attached"] == true) ||
			(word == "supersede_key" && fields["supersede_key"] != nil) ||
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
	errLine("fabd refused the %s hint (an older server); submitting once without it", strings.Join(dropped, " and "))
	return CallRetrying(b, proto.Request{Op: "job.submit", Fields: fields}, key)
}

var HubPortWaitDelays = [2]time.Duration{5 * time.Second, 60 * time.Second}

// HubPortBound is how long one submit may look for its box, waits and refused forwards together, and what names it.
func HubPortBound(b *Binding, wallMS int64) (time.Duration, string) {
	if wallMS > 0 {
		return time.Duration(wallMS) * time.Millisecond, "its --wall"
	}
	var door *Door
	if b != nil {
		door = b.Gateway
	}
	return seconds(doorSetting(door, "hub_port_place_wait_s")), "client.hub_port_place_wait_s"
}

func HubPortPreview(b *Binding, fields map[string]any, key string, began time.Time, wallMS int64, quiet bool) (string, error) {
	bound, named := HubPortBound(b, wallMS)
	delay, said := HubPortWaitDelays[0], false
	for {
		reply, err := CallRetrying(b, proto.Request{Op: "job.preview", Fields: fields}, key)
		if err == nil {
			host := Str(reply["transport_host"])
			if host == "" {
				host = Str(reply["host"])
			}
			if host == "" {
				return "", errors.New("native hub-port placement UNKNOWN; nothing was submitted")
			}
			return host, nil
		}
		var refused *Refused
		if !errors.As(err, &refused) || refused.Code != "PLACEMENT_UNKNOWN" {
			return "", err
		}
		waited := time.Since(began)
		if waited+delay > bound {
			errLine("no node could take this hub-port job in %d s of waiting (%s %g s); nothing was submitted",
				int64(waited.Seconds()), named, bound.Seconds())
			return "", err
		}
		if !quiet || !said {
			said = true
			errLine("no node can take this hub-port job now; asking again in %g s, up to %g s (%s): %s",
				delay.Seconds(), bound.Seconds(), named, refused.Detail)
		}
		time.Sleep(delay)
		delay = min(delay*2, HubPortWaitDelays[1])
	}
}

// NodeList calls node.list (NOT nodes.list).
func NodeList(b *Binding) ([]any, error) {
	reply, err := CallRetrying(b, proto.Request{Op: "node.list"}, "")
	if err != nil {
		return nil, err
	}
	nodes, _ := reply["nodes"].([]any)
	return nodes, nil
}

// Whoami calls whoami.
func Whoami(b *Binding) (map[string]any, error) {
	return CallRetrying(b, proto.Request{Op: "whoami"}, "")
}

// JobGet calls job.get using the exact server field name "job" (NOT job_id).
func JobGet(b *Binding, project, jobID string) (map[string]any, error) {
	reply, err := CallRetrying(b, proto.Request{Op: "job.get", Fields: map[string]any{"project": firstNonEmpty(project, b.Project), "job": jobID}}, "")
	if err != nil {
		return nil, err
	}
	doc, ok := reply["job"].(map[string]any)
	if !ok {
		return nil, fmt.Errorf("fab: job.get reply carried no job")
	}
	return doc, nil
}

// JobListOptions carries the filters for job.list.
type JobListOptions struct {
	Project     string
	Live        bool
	State       string
	Limit       int
	Before      *int64
	SubmittedBy string
	Tree        string
	Lane        string
	Seat        string
	Compact     bool
}

// JobListWithState calls job.list with optional live, state, limit, before cursor, and
// submitted_by (FLEET/NAME). When submittedBy is non-empty, refuses any reply whose
// filters.submitted_by does not echo it (an older fabd ignores submitted_by and would
// return every submitter's jobs).
func JobListWithState(b *Binding, project string, live bool, state string, limit int, before *int64, submittedBy string) (map[string]any, error) {
	return JobListWithOptions(b, JobListOptions{
		Project:     project,
		Live:        live,
		State:       state,
		Limit:       limit,
		Before:      before,
		SubmittedBy: submittedBy,
	})
}

func JobListWithOptions(b *Binding, opts JobListOptions) (map[string]any, error) {
	fields := map[string]any{"project": firstNonEmpty(opts.Project, b.Project)}
	if opts.Limit > 0 {
		fields["limit"] = opts.Limit
	}
	if opts.Live {
		fields["live"] = true
	}
	if opts.State != "" {
		fields["state"] = opts.State
	}
	if opts.Before != nil {
		fields["before"] = *opts.Before
	}
	if opts.SubmittedBy != "" {
		fields["submitted_by"] = opts.SubmittedBy
	}
	if opts.Tree != "" {
		fields["tree"] = opts.Tree
	}
	if opts.Lane != "" {
		fields["lane"] = opts.Lane
	}
	if opts.Seat != "" {
		fields["seat"] = opts.Seat
	}
	if opts.Compact {
		fields["compact"] = true
	}
	reply, err := CallRetrying(b, proto.Request{Op: "job.list", Fields: fields}, "")
	if err != nil {
		return nil, err
	}
	if _, ok := reply["jobs"]; !ok {
		return nil, fmt.Errorf("fab: job.list reply carried no jobs")
	}
	if opts.SubmittedBy != "" {
		filters, _ := reply["filters"].(map[string]any)
		if got, _ := filters["submitted_by"].(string); got != opts.SubmittedBy {
			return nil, fmt.Errorf("fab job list: this fabd did not apply submitted_by %s (its reply names filters %v); it predates the submitter filter", opts.SubmittedBy, reply["filters"])
		}
	}
	if opts.Tree != "" {
		filters, _ := reply["filters"].(map[string]any)
		if got, _ := filters["tree"].(string); !strings.EqualFold(got, opts.Tree) {
			return nil, fmt.Errorf("fab job list: this fabd did not apply tree %s (its reply names filters %v); it predates the tree filter", opts.Tree, reply["filters"])
		}
	}
	if opts.Lane != "" {
		filters, _ := reply["filters"].(map[string]any)
		wantLane, _, _ := strings.Cut(strings.TrimSpace(opts.Lane), "~")
		if got, _ := filters["lane"].(string); got != wantLane {
			return nil, fmt.Errorf("fab job list: this fabd did not apply lane %s (its reply names filters %v); it predates the lane filter", opts.Lane, reply["filters"])
		}
	}
	if opts.Seat != "" {
		filters, _ := reply["filters"].(map[string]any)
		if got, _ := filters["seat"].(string); got != opts.Seat {
			return nil, fmt.Errorf("fab job list: this fabd did not apply seat %s (its reply names filters %v); it predates the seat filter", opts.Seat, reply["filters"])
		}
	}
	return reply, nil
}

// JobLog calls job.log using the exact server field name "job" (NOT job_id).
// attempt names the attempt whose log is read; "" is the job's newest one.
func JobLog(b *Binding, project, jobID, attempt string, offset, limit int64, node bool) (map[string]any, error) {
	fields := map[string]any{"project": firstNonEmpty(project, b.Project), "job": jobID, "attempt": attempt, "offset": offset}
	if limit >= 0 {
		fields["limit"] = limit
	}
	if node {
		fields["node"] = true
	}
	return CallLog(b, fields)
}

// JobCancel calls job.cancel using the exact server field name "job" (NOT job_id).
func JobCancel(b *Binding, project, jobID, key, reason string) (map[string]any, error) {
	if key == "" {
		key = NewKey()
	}
	fields := CancelFields(firstNonEmpty(project, b.Project), jobID, key, reason)
	return CallRetrying(b, proto.Request{Op: "job.cancel", Fields: fields}, key)
}
