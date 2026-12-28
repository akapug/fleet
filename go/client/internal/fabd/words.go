package fabd

import (
	"errors"
	"fmt"
	"math"
	"slices"
	"strconv"
	"strings"
	"time"
	"unicode"

	"github.com/akapug/fleet/client/internal/proto"
)

// The words both programs print from a fabd record.

// Number reads a reply's numeric field, integer or not; ok=false when absent or non-finite.
func Number(v any) (float64, bool) {
	var f float64
	switch n := v.(type) {
	case interface{ Float64() (float64, error) }:
		var err error
		if f, err = n.Float64(); err != nil {
			return 0, false
		}
	case float64:
		f = n
	case int:
		return float64(n), true
	case int64:
		return float64(n), true
	default:
		return 0, false
	}
	if math.IsNaN(f) || math.IsInf(f, 0) {
		return 0, false
	}
	return f, true
}

func HotWord(row map[string]any) string {
	hot, ok := row["hot"].(map[string]any)
	if !ok || len(hot) == 0 {
		return "-"
	}
	word := PyStr(hot["mount"])
	if row["hot_io_memory"] == true {
		word = "in memory"
	}
	if Str(hot["state"]) == "misplaced" {
		word += "!MISPLACED"
	}
	return word
}

func HoldWord(row map[string]any) string {
	hold, ok := row["hold"].(map[string]any)
	if !ok || len(hold) == 0 {
		return "-"
	}
	reason := PyStr(hold["reason"])
	if !Truthy(hold["reason"]) {
		reason = "no reason"
	}
	return "HELD(" + reason + ")"
}

func GBWord(row map[string]any, name string) string {
	if mb, ok := Number(row[name]); ok {
		return strconv.FormatFloat(mb/1024, 'f', 0, 64)
	}
	return "-"
}

func OrDash(row map[string]any, name string) string {
	if value, ok := row[name]; ok && value != nil {
		return PyStr(value)
	}
	return "-"
}

func VolumeWord(volume map[string]any) string {
	word := PyStr(volume["name"]) + " " + PyStr(volume["mode"]) + " " + PyStr(volume["path"])
	if Str(volume["mode"]) == "rw" {
		word += " " + GBWord(volume, "free_mb") + " GB free"
		if floor, ok := Number(volume["min_free_gb"]); ok && floor != 0 {
			word += " (floor " + strconv.FormatFloat(floor, 'g', 6, 64) + ")"
		}
	}
	if Str(volume["state"]) != "ok" {
		word += " " + strings.ToUpper(PyStr(volume["state"]))
	}
	return word
}

func RebootLines(b *Binding) ([]string, error) {
	reply, err := CallRetrying(b, proto.Request{
		Op:     "node.reboot",
		Fields: map[string]any{"action": "status"},
	}, "")
	if err != nil {
		return nil, err
	}
	rows, _ := reply["nodes"].([]any)
	lines := make([]string, 0, len(rows))
	for _, one := range rows {
		row, _ := one.(map[string]any)
		lines = append(lines, fmt.Sprintf("REBOOT %-10s %s", HoldNodeName(row), Str(row["line"])))
	}
	return lines, nil
}

func HoldNodeName(row map[string]any) string {
	if s := Str(row["node"]); s != "" {
		return s
	}
	return Str(row["host"])
}

func MeterExit(meter map[string]any, check bool) int {
	if !check {
		return 0
	}
	switch meter["state"] {
	case "RED":
		return 2
	case "OK":
		return 0
	default:
		return 3
	}
}

// ExcludeHosts reads a list of node names, split on commas and spaces: FAB_EXCLUDE_HOSTS and --exclude-host (fabd never
// runs the job there: it waits, and its reason names them), and FAB_AVOID_HOSTS (a wish fabd drops, with a note on the
// job, once node.pin_patience_s passes and no other node fits).
func ExcludeHosts(raw string) []string {
	seen := map[string]bool{}
	out := []string{}
	for _, name := range strings.FieldsFunc(raw, func(r rune) bool { return r == ',' || unicode.IsSpace(r) }) {
		if !seen[name] {
			seen[name] = true
			out = append(out, name)
		}
	}
	slices.Sort(out)
	return out
}

func ExitSortKey(key string) string {
	if n, err := strconv.Atoi(key); err == nil {
		return fmt.Sprintf("%012d", n)
	}
	return "\x7f" + key
}

func PrintExitRow(v any) {
	doc, _ := v.(map[string]any)
	if code, ok := NumIntOK(doc["exit_code"]); ok {
		fmt.Printf("%s exit=%d\n", PyStr(doc["job_id"]), code)
		return
	}
	if RunnerDialect() {
		fmt.Println(RunnerRow(doc))
		return
	}
	fmt.Printf("%s %s\n", PyStr(doc["job_id"]), PyStr(doc["state"]))
}

func StampJobID(doc any) {
	m, _ := doc.(map[string]any)
	if m == nil {
		return
	}
	if id := Str(m["job_id"]); id != "" && Str(m["id"]) == "" {
		m["id"] = id
	}
}

func StampJobListIDs(rows any) {
	items, _ := rows.([]any)
	for _, item := range items {
		StampJobID(item)
	}
}

// EnrichFailedJobs ensures every `fab job list --failed` row carries top-level id, job_id, lane, seat (from serves,
// never submitted_by), and the ready log command (`fab job log ID [--project P]`).
func EnrichFailedJobs(rows any, explicitProject string) {
	items, _ := rows.([]any)
	for _, item := range items {
		m, _ := item.(map[string]any)
		if m == nil {
			continue
		}
		StampJobID(m)
		id := Str(m["id"])
		serves, _ := m["serves"].(map[string]any)
		m["seat"] = strings.TrimSpace(Str(serves["seat"]))
		m["lane"] = strings.TrimSpace(Str(serves["lane"]))
		if id != "" {
			cmd := "fab job log " + id
			if explicitProject != "" {
				cmd += " --project " + explicitProject
			}
			m["log_cmd"] = cmd
		}
	}
}

// FailedJobLines is the plain `fab job list --failed`: one line a row EnrichFailedJobs has filled.
func FailedJobLines(rows any) []string {
	items, _ := rows.([]any)
	lines := make([]string, 0, len(items))
	or := func(s string) string {
		if s == "" {
			return "-"
		}
		return s
	}
	for _, item := range items {
		m, _ := item.(map[string]any)
		if m == nil {
			continue
		}
		when := "-"
		if ms, ok := Number(m["finished_ms"]); ok && ms > 0 {
			when = time.UnixMilli(int64(ms)).Format("01-02 15:04 MST")
		}
		why := strings.Join(strings.Fields(Str(m["reason"])), " ")
		if r := []rune(why); len(r) > 100 {
			why = string(r[:100]) + "…"
		}
		if code, ok := NumIntOK(m["exit_code"]); ok && why == "" {
			why = fmt.Sprintf("exit %d", code)
		}
		lines = append(lines, strings.Join([]string{when, or(Str(m["assigned_host"])), or(Str(m["seat"])), or(Str(m["lane"])), or(why), or(Str(m["log_cmd"]))}, "  "))
	}
	if len(lines) == 0 {
		lines = append(lines, "no failed job in this list")
	}
	return lines
}

// NotYourJob says what fabd's bare DENIED means for a verb that names a job: it answers so for a job of another project
// and for one this login holds no grant on, and never which.
func NotYourJob(err error, project, job string) error {
	var refused *Refused
	if job == "" || !errors.As(err, &refused) || refused.Code != "FORBIDDEN" || refused.Detail != "DENIED" {
		return err
	}
	return &Refused{Code: refused.Code, Reply: refused.Reply,
		Detail: fmt.Sprintf("%s is not in project %s, or your login may not read it; --project P names the job's own", job, project)}
}
