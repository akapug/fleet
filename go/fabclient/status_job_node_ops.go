// Typed fabd RPC helpers and gen3 line formatters (ALL-HANDS Rows 20, 22, 27):
// plain status.read, job.top, node.holds, node.book, admin.node.hold, node.maintenance, node.gc,
// and exact gen3 BOOKED/MAINT line rendering (gen3 client/cmd/fabc/{read,nodes,maintenance,main}.go).
package fabclient

import (
	"errors"
	"fmt"
	"strings"
	"time"
)

const nodeGCCallTimeout = 300 * time.Second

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

// StatusRead calls status.read for plain/census status reads (gen3 client/cmd/fabc/read.go cmdStatus).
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
	return CallRetrying(b, Request{Op: "status.read", Fields: fields}, "")
}

// JobTop calls job.top using the exact server field name "job" (gen3 client/cmd/fabc/main.go `fab job top`).
func JobTop(b *Binding, project, jobID string) (map[string]any, error) {
	if strings.TrimSpace(jobID) == "" {
		return nil, errors.New("fab job top: name a job")
	}
	if project == "" {
		project = b.Project
	}
	return CallRetrying(b, Request{Op: "job.top", Fields: map[string]any{
		"project": project,
		"job":     jobID,
	}}, "")
}

// NodeHolds calls node.holds for `fab book list` and `fab maint` listing (gen3 client/cmd/fabc/nodes.go holdRows/bookEnded).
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
	return CallRetrying(b, Request{Op: "node.holds", Fields: fields}, "")
}

// NodeBook calls node.book (`set`, `yield`, `end`, `started`, `purpose`, `touch`; gen3 client/cmd/fabc/nodes.go cmdBook).
// Sends both "node" and "host" so both gen3 and gen5 fabd servers accept the request without mutating callerFields.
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
	return Call(b, Request{Op: "node.book", Fields: fields}, "", 0)
}

// NodeHold calls admin.node.hold for `fab maint HOST [set] HOURS [REASON]` and `fab maint HOST clear`
// with optional `--if-reason-prefix` guard (gen3 client/cmd/fabc/nodes.go cmdMaint). hours == 0 clears the hold.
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
	return Call(b, Request{Op: "admin.node.hold", Fields: fields}, "", 0)
}

// NodeMaintenance calls node.maintenance for `fab maint ask|record|share|deny|sync|started HOST`
// (gen3 client/cmd/fabc/maintenance.go cmdMaintenance).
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
	return Call(b, Request{Op: "node.maintenance", Fields: fields}, "", 0)
}

// NodeGC calls node.gc for `fab gc HOST [DAYS]` (gen3 client/cmd/fabc/nodes.go cmdGc).
// Sends both "host" and "node" for gen3/gen5 wire compatibility plus an idempotency key.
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
	return Call(b, Request{Op: "node.gc", Fields: fields}, "", nodeGCCallTimeout)
}

// HoursLeft formats remaining seconds until expiry as gen3's "%dh%02dm" (client/cmd/fabc/nodes.go hoursLeft).
func HoursLeft(until, moment int64) string {
	left := until - moment
	return fmt.Sprintf("%dh%02dm", left/3600, left%3600/60)
}

func whenSaidUTC(epoch int64) string {
	return time.Unix(epoch, 0).UTC().Format("Mon 15:04Z")
}

// FormatMaintLine renders one `fab maint` listing row matching gen3 client/cmd/fabc/nodes.go:297
// and scripts/box-booking.py:3135 maint_reasons.
func FormatMaintLine(node string, until, moment int64, reason string) string {
	if reason == "" {
		reason = "(none)"
	}
	return fmt.Sprintf("MAINT %-10s expires in %s  reason: %s", node, HoursLeft(until, moment), reason)
}

// FormatBookLine renders one `fab book list` row matching gen3 client/cmd/fabc/nodes.go:449-470
// and fab/bin/fabbook.py:11-12 BOOK_LINE.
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
	if _, yielded := book["yielded"].(map[string]any); yielded {
		shape += " yielded"
	}
	return fmt.Sprintf("BOOKED %-10s %-8s holder=%s until %s (in %s) prio=%s book=%s%s%s",
		node, Str(book["state"]), Str(book["holder"]), whenSaidUTC(until), HoursLeft(until, moment),
		PyStr(book["prio"]), Str(book["id"]), shape, purpose)
}
