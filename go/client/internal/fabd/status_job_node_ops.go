package fabd

import (
	"encoding/json"
	"errors"
	"fmt"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/sock"
)

var nodeGCPassBound = 1800 * time.Second

// nodeGCTimeoutKey is node.gc_timeout_s, the pass bound a node's own gc uses (fleetd-fab node_gc.rs, the same key
// engine.rs reads for a slot's idle reading). A node raised past the default allows a pass longer than it, so the wait
// follows the setting; a number of 0 or less is no bound, so the compiled default stands.
const nodeGCTimeoutKey = "node.gc_timeout_s"

func nodeGCTimeout(b *Binding) time.Duration {
	if secs := nodeGCSetting(b); secs > 0 {
		return time.Duration(secs) * time.Second
	}
	return nodeGCPassBound
}

// nodeGCSetting reads node.gc_timeout_s for b as whole seconds: the fab settings the one Go fab settings reader names
// when the call goes by a door (a machine other than the hub reads its own <fab home>), else the settings of the state
// root this call's socket stands in. A number of 0 or less is no bound, and a setting that does not read is no bound:
// the compiled default stands.
func nodeGCSetting(b *Binding) int64 {
	if b != nil && b.Gateway != nil {
		return fabSettingInt(nodeGCTimeoutKey, "")
	}
	if raw, ok := sock.OpSettings(b.Socket)[nodeGCTimeoutKey]; ok {
		var secs float64
		if json.Unmarshal(raw, &secs) == nil && secs > 0 {
			return int64(secs)
		}
	}
	return 0
}

// fabSettingInt reads one whole-number fab setting through the one Go fab settings reader (computeroute.go's
// newRouteSettings: a fabsettings.Reader over the release catalog's law, the embedded shippedRouteLaws, and
// <fab home>/_global/settings.json and the project's). A home that
// does not resolve, a file that does not read, a key the catalog ships no law for, or a value that is no whole number
// answers 0: no bound.
func fabSettingInt(key, project string) int64 {
	state, err := NewRouteState("")
	if err != nil {
		return 0
	}
	value, err := state.Setting(key, project)
	if err != nil {
		return 0
	}
	if n, ok := NumIntOK(value); ok && n > 0 {
		return n
	}
	return 0
}

// StatusOptions parameterizes a plain status.read call (`fab status [--json] [--limit N] [--live] [--history] [HOST [JOB]]`).
type StatusOptions struct {
	Project      string
	Host         string
	Job          string
	Live         bool
	History      bool
	Limit        *int
	LimitDefault bool
}

func StatusRead(b *Binding, opts StatusOptions) (map[string]any, error) {
	if opts.History && (opts.Limit != nil || opts.LimitDefault) {
		return nil, errors.New("fab status: --history and --limit used together")
	}
	if opts.Limit != nil && *opts.Limit < 0 {
		return nil, errors.New("fab: --limit needs a nonnegative whole number")
	}
	project := opts.Project
	if project == "" {
		project = b.Project
	}
	fields := map[string]any{
		"project": project,
		"live":    opts.Live,
		"history": opts.History,
	}
	if opts.Host != "" {
		fields["host"] = opts.Host
	}
	if opts.Job != "" {
		fields["job"] = opts.Job
	}
	if opts.LimitDefault {
		fields["limit"] = "default"
	} else if opts.Limit != nil {
		fields["limit"] = *opts.Limit
	}
	return CallRetrying(b, proto.Request{Op: "status.read", Fields: fields}, "")
}

func JobTop(b *Binding, project, jobID string) (map[string]any, error) {
	if strings.TrimSpace(jobID) == "" {
		return nil, errors.New("fab job top: name a job")
	}
	if project == "" {
		project = b.Project
	}
	return CallRetrying(b, proto.Request{Op: "job.top", Fields: map[string]any{
		"project": project,
		"job":     jobID,
	}}, "")
}

func NodeHolds(b *Binding, ended bool, hours int) (map[string]any, error) {
	if hours < 0 {
		return nil, errors.New("fab: --hours must be a non-negative whole number")
	}
	fields := map[string]any{}
	if ended {
		fields["ended"] = true
		if hours > 0 {
			fields["hours"] = hours
		}
	}
	return CallRetrying(b, proto.Request{Op: "node.holds", Fields: fields}, "")
}

func NodeBook(b *Binding, host, action string, callerFields map[string]any) (map[string]any, error) {
	if strings.TrimSpace(host) == "" {
		return nil, errors.New("fab book: name a host")
	}
	fields := make(map[string]any, len(callerFields)+3)
	for k, v := range callerFields {
		fields[k] = v
	}
	fields["node"] = host
	fields["host"] = host
	if action != "" {
		fields["action"] = action
	}
	// One seat signs as another principal in each project's folder: its bookings stay its own across them.
	if from := Caller(); len(from) > 0 {
		fields["from"] = from
	}
	return Call(b, proto.Request{Op: "node.book", Fields: fields}, "", 0)
}

func NodeHold(b *Binding, host string, hours int, reason, ifReasonPrefix string) (map[string]any, error) {
	if strings.TrimSpace(host) == "" {
		return nil, errors.New("fab maint: name a host")
	}
	if hours < 0 {
		return nil, errors.New("fab maint: hours must be non-negative (0 clears)")
	}
	fields := map[string]any{
		"node":  host,
		"host":  host,
		"hours": hours,
	}
	if hours == 0 {
		fields["release"] = true
	} else if reason != "" {
		fields["reason"] = reason
	}
	if ifReasonPrefix != "" {
		fields["if_reason_prefix"] = ifReasonPrefix
	}
	if from := Caller(); len(from) > 0 {
		fields["from"] = from
	}
	return Call(b, proto.Request{Op: "admin.node.hold", Fields: fields}, "", 0)
}

func NodeMaintenance(b *Binding, host, action, target string, hours int) (map[string]any, error) {
	if strings.TrimSpace(host) == "" {
		return nil, errors.New("fab maint: name a host")
	}
	switch action {
	case "ask", "record", "share", "deny", "sync", "started":
	default:
		return nil, fmt.Errorf("fab maint: unknown maintenance action %q", action)
	}
	if hours < 0 {
		return nil, errors.New("fab maint: hours must be non-negative")
	}
	fields := map[string]any{
		"action": action,
		"node":   host,
		"host":   host,
	}
	if target != "" {
		fields["target"] = target
	}
	if hours > 0 {
		fields["hours"] = hours
	}
	return Call(b, proto.Request{Op: "node.maintenance", Fields: fields}, "", 0)
}

func NodeGC(b *Binding, host string, dry bool, days *int, key string) (map[string]any, error) {
	if strings.TrimSpace(host) == "" {
		return nil, errors.New("fab gc: name a host")
	}
	if days != nil && *days < 0 {
		return nil, errors.New("fab gc: days must be a non-negative whole number")
	}
	if key == "" {
		key = NewKey()
	}
	fields := map[string]any{
		"host": host,
		"node": host,
		"key":  key,
	}
	if dry {
		fields["dry"] = true
	}
	if days != nil {
		fields["days"] = *days
	}
	return Call(b, proto.Request{Op: "node.gc", Fields: fields}, "", nodeGCTimeout(b))
}

func HoursLeft(until, moment int64) string {
	left := until - moment
	return fmt.Sprintf("%dh%02dm", left/3600, left%3600/60)
}

func WhenSaidUTC(epoch int64) string {
	return time.Unix(epoch, 0).UTC().Format("Mon 15:04Z")
}

// MaintNoEnd is node_drain::NO_END_S, the persisted equivalent of node.holds until:null.
const MaintNoEnd int64 = 253_402_300_799

func FormatMaintLine(node string, until, moment int64, reason string) string {
	if reason == "" {
		reason = "(none)"
	}
	expiry := "unknown"
	switch {
	case until == MaintNoEnd:
		expiry = "indefinite"
	case until > 0 && moment > 0:
		expiry = HoursLeft(until, moment)
	}
	return fmt.Sprintf("MAINT %-10s expires in %s  reason: %s", node, expiry, reason)
}

func FormatBookLine(node string, until, moment int64, book map[string]any) string {
	purpose := Str(book["purpose"])
	if purpose != "" {
		purpose = "  purpose: " + purpose
	}
	shape := ""
	if cores := NumInt(book["cores"]); cores > 0 {
		shape = fmt.Sprintf(" cores=%d", cores)
	}
	if gb := NumInt(book["mem_gb"]); gb > 0 {
		shape += fmt.Sprintf(" mem=%dGB", gb)
	}
	if NumInt(book["started"]) > 0 {
		shape += " started"
	}
	if gave, yielded := book["yielded"].(map[string]any); yielded {
		shape += " yielded"
		if at := NumInt(gave["at"]); at > 0 {
			purpose += "  lent to queued fab work since " + WhenSaidUTC(at) + "; a job that names it takes it back"
		}
	} else if lent, ok := book["lent"].(map[string]any); ok {
		purpose += fmt.Sprintf("  lent %d times, last at %s", NumInt(lent["times"]), WhenSaidUTC(NumInt(lent["last_at"])))
	}
	return fmt.Sprintf("BOOKED %-10s %-8s holder=%s until %s (in %s) prio=%s book=%s%s%s",
		node, Str(book["state"]), Str(book["holder"]), WhenSaidUTC(until), HoursLeft(until, moment),
		PyStr(book["prio"]), Str(book["id"]), shape, purpose)
}
