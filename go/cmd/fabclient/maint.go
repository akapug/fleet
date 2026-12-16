// Maintenance, GC, kill, and node-listing CLI verbs (gen3 client/cmd/fabc/nodes.go, client/cmd/fabc/maintenance.go, and client/cmd/fabc/oldforms.go).
package main

import (
	"context"
	"fmt"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet-gen5/go/fabclient"
)

const (
	maintUsage = "usage: fab maint [HOST [set] HOURS [reason] | HOST clear | clear HOST] [--if-reason-prefix P] [--client-root DIR] [--project P] [--own-connection]\n" +
		"       fab maint ask HOST | share HOST SEAT [HOURS] | deny HOST ASKER | sync HOST | started HOST\n" +
		"       fab maint reboot [HOST --when-idle [--reason R] [--ack-drop UNIT]... | HOST --ack-drop UNIT... | HOST cancel]"
	maintActionUsage = "usage: fab maint ask HOST | share HOST SEAT [HOURS] | deny HOST ASKER | sync HOST | started HOST"
	maintRebootUsage = "usage: fab maint reboot [HOST --when-idle [--reason R] [--ack-drop UNIT]... | HOST --ack-drop UNIT... | HOST cancel]"
	gcUsage          = "usage: fab gc HOST [DAYS] [--client-root DIR] [--own-connection]"
	killUsage        = "usage: fab kill [HOST] JOB_ID [--project P] [--key K] [--reason TEXT] [--client-root DIR]"
	artifactsUsage   = "usage: fab artifacts [HOST] JOB_ID [--project P] [--client-root DIR]"
)

func validDMSeat(seat string) bool {
	if seat == "" || strings.HasPrefix(seat, "-") {
		return false
	}
	return !strings.ContainsAny(seat, " \t\r\n\x00")
}

func addHoursEpoch(now int64, hours int) int64 {
	if hours <= 0 {
		return now
	}
	h := int64(hours)
	const maxHours = math.MaxInt64 / 3600
	if h > maxHours || now > math.MaxInt64-h*3600 {
		return math.MaxInt64
	}
	return now + h*3600
}

func maintenanceDM(seat, text string) error {
	if !validDMSeat(seat) {
		return fmt.Errorf("native DM: invalid seat %q", seat)
	}
	fleetcBin := ""
	if binary, err := os.Executable(); err == nil {
		if resolved, rerr := filepath.EvalSymlinks(binary); rerr == nil && resolved != "" {
			cand := filepath.Join(filepath.Dir(resolved), "fleetc")
			if st, serr := os.Stat(cand); serr == nil && !st.IsDir() {
				fleetcBin = cand
			}
		}
	}
	if fleetcBin == "" {
		found, err := exec.LookPath("fleetc")
		if err != nil {
			return fmt.Errorf("native DM to %s: fleetc not found (%w)", seat, err)
		}
		fleetcBin = found
	}
	ctx, cancel := context.WithTimeout(context.Background(), 10*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, fleetcBin, "chat", "dm", seat, "--", text)
	cmd.Env = os.Environ()
	out, err := cmd.CombinedOutput()
	if err != nil {
		return fmt.Errorf("native DM to %s: %s (%w)", seat, out, err)
	}
	return nil
}

func cmdMaintAction(b *fabclient.Binding, argv []string) int {
	action := argv[0]
	if len(argv) < 2 || len(argv) > 4 ||
		(action == "share" && len(argv) < 3) ||
		(action == "deny" && len(argv) != 3) ||
		((action == "ask" || action == "sync" || action == "started") && len(argv) != 2) {
		fmt.Fprintln(os.Stderr, maintActionUsage)
		return 1
	}
	host := argv[1]
	target := ""
	if len(argv) > 2 {
		target = argv[2]
	}
	if strings.HasPrefix(host, "-") || strings.HasPrefix(target, "-") {
		fmt.Fprintln(os.Stderr, maintActionUsage)
		return 1
	}
	hours := 0
	if len(argv) > 3 {
		h, err := strconv.Atoi(strings.TrimSpace(argv[3]))
		if err != nil || h < 1 {
			fmt.Fprintln(os.Stderr, maintActionUsage)
			return 1
		}
		hours = h
	}
	reply, err := fabclient.NodeMaintenance(b, host, action, target, hours)
	if err != nil {
		return maintAnswerErr(err)
	}
	if action == "ask" && fabclient.Truthy(reply["held"]) && !fabclient.Truthy(reply["already_holder"]) {
		reached := []string{}
		holders, _ := reply["holders"].([]any)
		for _, one := range holders {
			h, _ := one.(map[string]any)
			seat := fabclient.Str(h["name"])
			text := "[ACT] " + fabclient.Str(reply["requester"]) + " asks to co-hold " + host +
				". To share without removing a holder: fab maint share " + host + " " + fabclient.Str(reply["requester"]) + " [hours]"
			if err := maintenanceDM(seat, text); err != nil {
				fmt.Fprintf(os.Stderr, "fab: %v\n", err)
				continue
			}
			reached = append(reached, fabclient.Str(h["principal"]))
		}
		if len(reached) == 0 {
			fmt.Fprintln(os.Stderr, "maint ask: no holder received a native DM; no ask recorded and no override clock started")
			return 1
		}
		recordFields := map[string]any{
			"action":  "record",
			"node":    host,
			"host":    host,
			"token":   reply["token"],
			"reached": reached,
		}
		reply, err = fabclient.Call(b, fabclient.Request{Op: "node.maintenance", Fields: recordFields}, "", 0)
		if err != nil {
			return maintAnswerErr(err)
		}
	}
	if action == "deny" && fabclient.Truthy(reply["recorded"]) {
		if err := maintenanceDM(target, "[FYI] Your request to co-hold "+host+" was denied; the maintenance window stays shut."); err != nil {
			fmt.Fprintf(os.Stderr, "fab: denial recorded, but %v\n", err)
		}
	}
	return printJSON(reply)
}

func cmdMaint(args []string) int {
	if len(args) >= 2 && args[0] == "reboot" && wantsHelpArg(args[1:]) {
		fmt.Println(maintRebootUsage)
		return 0
	}
	if wantsHelpArg(args) {
		fmt.Println(maintUsage)
		return 0
	}
	prefix, guarded, argv, err := takeFlag(args, "--if-reason-prefix")
	if err != nil {
		fmt.Fprintln(os.Stderr, err.Error())
		return 1
	}
	b, err := nodeBinding(&argv)
	if err != nil {
		fmt.Fprintln(os.Stderr, err.Error())
		return 1
	}
	if len(argv) == 0 {
		if guarded {
			fmt.Fprintln(os.Stderr, "maint: --if-reason-prefix requires a set or clear mutation")
			return 1
		}
		reply, err := fabclient.NodeHolds(b, false, 0)
		if err != nil {
			return maintAnswerErr(err)
		}
		holds, _ := reply["holds"].([]any)
		moment := replyReadAt(reply)
		for _, one := range holds {
			row, _ := one.(map[string]any)
			fmt.Println(fabclient.FormatMaintLine(holdNodeName(row), holdUntilEpoch(row), moment, fabclient.Str(row["reason"])))
		}
		if len(holds) == 0 {
			fmt.Println("no nodes under maintenance")
		}
		// Reboot lines under the holds; a fabd without node.reboot has none to give, and the list stands.
		lines, _ := rebootLines(b)
		for _, line := range lines {
			fmt.Println(line)
		}
		return 0
	}
	switch argv[0] {
	case "reboot":
		if guarded {
			fmt.Fprintln(os.Stderr, "--if-reason-prefix applies only to maintenance set or clear")
			return 1
		}
		return cmdMaintReboot(b, argv[1:])
	case "share", "ask", "deny", "sync", "started":
		if guarded {
			fmt.Fprintln(os.Stderr, "--if-reason-prefix applies only to maintenance set or clear")
			return 1
		}
		return cmdMaintAction(b, argv)
	}
	const use = "usage: fab maint HOST [set] HOURS [reason] | HOST clear | clear HOST [--if-reason-prefix P]"
	if i := slices.IndexFunc(argv, func(w string) bool { return strings.HasPrefix(w, "--") }); i >= 0 && (i < 2 || len(argv) > 1 && argv[1] == "set" && i < 3) {
		fmt.Fprintln(os.Stderr, "unknown flag "+argv[i]+" for 'fab maint'; it takes --if-reason-prefix ("+use+")")
		return 1
	}
	if argv[0] == "clear" || (len(argv) > 1 && argv[1] == "clear") {
		if len(argv) != 2 {
			fmt.Fprintln(os.Stderr, use)
			return 1
		}
		host := argv[0]
		if host == "clear" {
			host = argv[1]
		}
		if strings.HasPrefix(host, "-") || host == "clear" {
			fmt.Fprintln(os.Stderr, use)
			return 1
		}
		if _, err := fabclient.NodeHold(b, host, 0, "", prefix); err != nil {
			return maintHoldAnswerErr(err)
		}
		fmt.Printf("maintenance cleared for %s\n", host)
		return 0
	}
	host, rest := argv[0], argv[1:]
	if strings.HasPrefix(host, "-") {
		fmt.Fprintln(os.Stderr, "unknown flag "+host+" for 'fab maint'; it takes --if-reason-prefix ("+use+")")
		return 1
	}
	if len(rest) > 0 && rest[0] == "set" {
		rest = rest[1:]
	}
	if len(rest) == 0 {
		fmt.Fprintln(os.Stderr, use)
		return 1
	}
	hours, herr := strconv.Atoi(strings.TrimSpace(rest[0]))
	if herr != nil || hours < 1 {
		fmt.Fprintf(os.Stderr, "fab: HOURS must be a positive integer; to end a window early: fab maint %s clear (%s)\n", host, use)
		return fabclient.ExitRefused
	}
	reason := strings.Join(rest[1:], " ")
	if reason == "" {
		reason = "intentional (operator)"
	}
	if reason == "book" || strings.HasPrefix(reason, "book:") || strings.HasPrefix(reason, "book ") {
		fmt.Fprintln(os.Stderr, "maint: a reason starting with 'book' is a booking's; fab book "+host+" --hours "+rest[0])
		return 1
	}
	reply, err := fabclient.NodeHold(b, host, hours, reason, prefix)
	if err != nil {
		return maintHoldAnswerErr(err)
	}
	until := holdUntilEpoch(reply)
	if until == 0 {
		until = addHoursEpoch(time.Now().Unix(), hours)
	}
	fmt.Printf("maintenance set: %s for %dh (until %s)\n", host, hours, time.Unix(until, 0).Format("Mon Jan  2 03:04:05 PM MST 2006"))
	fmt.Println("scope: fabd's placement: new jobs go elsewhere, one pinned here waits, a running job stays")
	fmt.Printf("mark the start when its run begins: fab maint started %s\n", host)
	return 0
}

func takeAllFlags(argv []string, name string) (values []string, rest []string, err error) {
	rest = make([]string, 0, len(argv))
	prefix := name + "="
	for i := 0; i < len(argv); i++ {
		if argv[i] == "--" {
			rest = append(rest, argv[i:]...)
			break
		}
		if argv[i] == name {
			if i+1 >= len(argv) {
				return nil, nil, fmt.Errorf("fab: %s needs a value", name)
			}
			values = append(values, argv[i+1])
			i++
			continue
		}
		if v, ok := strings.CutPrefix(argv[i], prefix); ok {
			values = append(values, v)
			continue
		}
		rest = append(rest, argv[i])
	}
	return values, rest, nil
}

func validAckDropUnit(w string) bool {
	if len(w) == 0 || len(w) > 255 || strings.HasPrefix(w, "-") {
		return false
	}
	for i := 0; i < len(w); i++ {
		c := w[i]
		isAlnum := (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9')
		if !isAlnum && c != '@' && c != '.' && c != '_' && c != ':' && c != '-' && c != '*' && c != '?' {
			return false
		}
	}
	return true
}

func rebootLines(b *fabclient.Binding) ([]string, error) {
	reply, err := fabclient.CallRetrying(b, fabclient.Request{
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
		lines = append(lines, fmt.Sprintf("REBOOT %-10s %s", holdNodeName(row), fabclient.Str(row["line"])))
	}
	return lines, nil
}

func isHoldNotYours(refused *fabclient.Refused) bool {
	if refused == nil {
		return false
	}
	if refused.Code == "HOLD_NOT_YOURS" {
		return true
	}
	if refused.Reply == nil {
		return false
	}
	if fabclient.Str(refused.Reply["error_kind"]) == "HOLD_NOT_YOURS" {
		return true
	}
	if details, ok := refused.Reply["details"].(map[string]any); ok {
		return fabclient.Str(details["error_kind"]) == "HOLD_NOT_YOURS"
	}
	return false
}

func maintHoldAnswerErr(err error) int {
	if refused, ok := err.(*fabclient.Refused); ok && isHoldNotYours(refused) {
		detail := refused.Detail
		if detail == "" && refused.Reply != nil {
			detail = fabclient.Str(refused.Reply["message"])
		}
		if detail == "" {
			detail = refused.Error()
		}
		fmt.Fprintf(os.Stderr, "fab maint: %s; unchanged\n", detail)
		return 3
	}
	return maintAnswerErr(err)
}

func maintRebootAnswerErr(err error) int {
	if refused, ok := err.(*fabclient.Refused); ok && refused.Reply != nil {
		if _, hasErr := refused.Reply["error"]; !hasErr {
			if reason := fabclient.Str(refused.Reply["reason"]); reason != "" {
				fmt.Fprintf(os.Stderr, "fab: REFUSED %s\n", reason)
				return fabclient.ExitRefused
			}
		}
	}
	return maintAnswerErr(err)
}

func cmdMaintReboot(b *fabclient.Binding, args []string) int {
	if wantsHelpArg(args) {
		fmt.Println(maintRebootUsage)
		return 0
	}
	reason, reasonFound, argv, err := takeFlag(args, "--reason")
	if err != nil {
		fmt.Fprintln(os.Stderr, err.Error())
		return 1
	}
	acks, argv, err := takeAllFlags(argv, "--ack-drop")
	if err != nil {
		fmt.Fprintln(os.Stderr, err.Error())
		return 1
	}
	whenIdle, argv := hasFlag(argv, "--when-idle")
	for _, unit := range acks {
		if !validAckDropUnit(unit) {
			fmt.Fprintf(os.Stderr, "fab: invalid --ack-drop unit %q (letters, digits, @._:-, * and ?)\n", unit)
			return 1
		}
	}
	for _, w := range argv {
		if strings.HasPrefix(w, "-") {
			fmt.Fprintf(os.Stderr, "unknown flag %s for 'fab maint reboot' (%s)\n", w, maintRebootUsage)
			return 1
		}
	}
	if len(argv) == 0 {
		if whenIdle || reasonFound || len(acks) > 0 {
			fmt.Fprintln(os.Stderr, maintRebootUsage)
			return 1
		}
		lines, err := rebootLines(b)
		if err != nil {
			return maintRebootAnswerErr(err)
		}
		if len(lines) == 0 {
			fmt.Println("no node is read for reboots (node.reboot_auto, node.reboot_report)")
		}
		for _, line := range lines {
			fmt.Println(line)
		}
		return 0
	}
	if len(argv) == 2 && argv[1] == "cancel" {
		if whenIdle || reasonFound || len(acks) > 0 || argv[0] == "cancel" {
			fmt.Fprintln(os.Stderr, maintRebootUsage)
			return 1
		}
		if _, err := fabclient.Call(b, fabclient.Request{
			Op:     "node.reboot",
			Fields: map[string]any{"action": "cancel", "node": argv[0]},
		}, "", 0); err != nil {
			return maintRebootAnswerErr(err)
		}
		fmt.Printf("REBOOT %s request cancelled\n", argv[0])
		return 0
	}
	if len(argv) != 1 || !(whenIdle || len(acks) > 0) || (reasonFound && !whenIdle) {
		fmt.Fprintln(os.Stderr, maintRebootUsage)
		return 1
	}
	host := argv[0]
	action, said := "request", "requested when idle"
	if !whenIdle {
		action, said = "ack", "accepts losing "+strings.Join(acks, ", ")+" at its next reboot"
	}
	if acks == nil {
		acks = []string{}
	}
	reply, err := fabclient.Call(b, fabclient.Request{
		Op: "node.reboot",
		Fields: map[string]any{
			"action":   action,
			"node":     host,
			"reason":   reason,
			"ack_drop": acks,
		},
	}, "", 0)
	if err != nil {
		return maintRebootAnswerErr(err)
	}
	line := ""
	rows, _ := reply["nodes"].([]any)
	for _, one := range rows {
		if row, _ := one.(map[string]any); holdNodeName(row) == host {
			if l := fabclient.Str(row["line"]); l != "" {
				line = ": " + l
			}
		}
	}
	if line == "" {
		if l := fabclient.Str(reply["line"]); l != "" {
			line = ": " + l
		}
	}
	fmt.Printf("REBOOT %s %s%s\n", host, said, line)
	return 0
}

func cmdGC(args []string) int {
	if wantsHelpArg(args) {
		fmt.Println(gcUsage)
		return 0
	}
	argv := append([]string(nil), args...)
	b, err := nodeBinding(&argv)
	if err != nil {
		fmt.Fprintln(os.Stderr, err.Error())
		return 1
	}
	if len(argv) == 0 || len(argv) > 2 || strings.HasPrefix(argv[0], "-") {
		fmt.Fprintln(os.Stderr, "fab gc needs a host: fab gc <host> [days=7]. fab nodes lists them")
		return 1
	}
	host := argv[0]
	var daysPtr *int
	if len(argv) == 2 {
		d, derr := strconv.Atoi(strings.TrimSpace(argv[1]))
		if derr != nil || d < 0 {
			fmt.Fprintf(os.Stderr, "fab gc: days must be a whole number (got '%s')\n", argv[1])
			return 1
		}
		daysPtr = &d
	}
	dry := os.Getenv("FAB_GC_DRY") == "1"
	reply, err := fabclient.NodeGC(b, host, dry, daysPtr, "")
	if err != nil {
		return maintAnswerErr(err)
	}
	if report := fabclient.Str(reply["report"]); report != "" {
		fmt.Print(report)
	}
	code := fabclient.NumInt(reply["exit_code"])
	if code == 0 {
		return 0
	}
	if code >= 1 && code <= 255 {
		return int(code)
	}
	return 1
}

func cmdOldJobForm(verb, usage string, args []string) int {
	if wantsHelpArg(args) {
		fmt.Println(usage)
		return 0
	}
	argv := append([]string(nil), args...)
	var flags []string
	for _, name := range []string{"--client-root", "--project", "--key", "--reason", "--generation"} {
		val, found, rest, err := takeFlag(argv, name)
		if err != nil {
			fmt.Fprintln(os.Stderr, err.Error())
			return 1
		}
		argv = rest
		if found {
			flags = append(flags, name, val)
		}
	}
	_, argv = hasFlag(argv, "--json")
	for _, w := range argv {
		if strings.HasPrefix(w, "-") {
			fmt.Fprintf(os.Stderr, "fab: unknown flag %q\n", w)
			return 1
		}
	}
	if len(argv) == 0 {
		fmt.Fprintf(os.Stderr, "fab %s: name a job\n", verb)
		return 1
	}
	if len(argv) == 2 {
		argv = argv[1:]
	} else if len(argv) > 2 {
		fmt.Fprintf(os.Stderr, "fab %s: unknown argument(s): %s\n", verb, strings.Join(argv, " "))
		return 1
	}
	line := append(append([]string{verb}, argv...), flags...)
	return cmdJob(line)
}

func cmdKill(args []string) int {
	return cmdOldJobForm("cancel", killUsage, args)
}

func cmdArtifacts(args []string) int {
	return cmdOldJobForm("artifacts", artifactsUsage, args)
}

const nodesRow = "%-12s %-4s %-7s %-6s %-7s %-7s %-12s %-7s %-5s %-24s %s\n"

// renderNodes renders gen3's human `fab nodes` table (client/cmd/fabc/oldforms.go renderNodes).
func renderNodes(nodes []any) string {
	var b strings.Builder
	fmt.Fprintf(&b, nodesRow, "NODE", "UP", "THREADS", "LOAD", "MEM-GB", "DISK-GB", "HOT-ON", "TMP-GB", "JOBS", "HOLD", "ROLES")
	for _, raw := range nodes {
		row, _ := raw.(map[string]any)
		nodeName := holdNodeName(row)
		if nodeName == "" {
			nodeName = fabclient.Str(row["name"])
		}
		if nodeName == "" {
			nodeName = fabclient.PyStr(row["node"])
		}
		late := fabclient.Str(row["probe_state"]) == "LATE"
		up := fabclient.Truthy(row["up"])
		upWord := "NO"
		if late {
			upWord = "LATE"
		} else if up {
			upWord = "yes"
		}
		last := fabclient.Str(row["reason"])
		switch {
		case late:
			last = fabclient.PyStr(row["probe_pending_reason"])
			if stale, ok := row["stale_s"]; ok {
				last += fmt.Sprintf("; last observation age=%ds", fabclient.NumInt(stale))
			}
		case up:
			last = strings.Join(pyStrSlice(row["roles"]), ",")
		}
		threads := orDash(row, "threads")
		if threads == "-" {
			threads = orDash(row, "total_cores")
		}
		fmt.Fprintf(&b, nodesRow, nodeName, upWord, threads, orDash(row, "load"),
			gbWord(row, "mem_free_mb"), gbWord(row, "disk_free_mb"), hotWord(row), gbWord(row, "scratch_free_mb"),
			orDash(row, "jobs"), holdWord(row), last)
		if fabclient.Truthy(row["probe_pending"]) && !late {
			fmt.Fprintf(&b, "  %s %s\n", nodeName, fabclient.PyStr(row["probe_pending_reason"]))
		}
		if browsers, ok := row["browsers"]; up && ok && browsers != nil {
			said := strings.Join(pyStrSlice(browsers), " ")
			if said == "" {
				said = "none"
			}
			fmt.Fprintf(&b, "  %s browsers: %s\n", nodeName, said)
		}
		if volumes, ok := row["volumes"].([]any); up && ok && len(volumes) > 0 {
			words := make([]string, 0, len(volumes))
			for _, v := range volumes {
				volume, _ := v.(map[string]any)
				words = append(words, volumeWord(volume))
			}
			fmt.Fprintf(&b, "  %s volumes: %s\n", nodeName, strings.Join(words, "; "))
		}
	}
	return b.String()
}

func orDash(row map[string]any, name string) string {
	if value, ok := row[name]; ok && value != nil {
		return fabclient.PyStr(value)
	}
	return "-"
}

func gbWord(row map[string]any, name string) string {
	if mb, ok := number(row[name]); ok {
		return strconv.FormatFloat(mb/1024, 'f', 0, 64)
	}
	return "-"
}

func hotWord(row map[string]any) string {
	hot, ok := row["hot"].(map[string]any)
	if !ok || len(hot) == 0 {
		return "-"
	}
	word := fabclient.PyStr(hot["mount"])
	if fabclient.Str(hot["state"]) == "misplaced" {
		word += "!MISPLACED"
	}
	return word
}

func holdWord(row map[string]any) string {
	hold, ok := row["hold"].(map[string]any)
	if !ok || len(hold) == 0 {
		return "-"
	}
	reason := fabclient.PyStr(hold["reason"])
	if !fabclient.Truthy(hold["reason"]) {
		reason = "no reason"
	}
	return "HELD(" + reason + ")"
}

func volumeWord(volume map[string]any) string {
	word := fabclient.PyStr(volume["name"]) + " " + fabclient.PyStr(volume["mode"]) + " " + fabclient.PyStr(volume["path"])
	if fabclient.Str(volume["mode"]) == "rw" {
		word += " " + gbWord(volume, "free_mb") + " GB free"
		if floor, ok := number(volume["min_free_gb"]); ok && floor != 0 {
			word += " (floor " + strconv.FormatFloat(floor, 'g', 6, 64) + ")"
		}
	}
	if fabclient.Str(volume["state"]) != "ok" {
		word += " " + strings.ToUpper(fabclient.PyStr(volume["state"]))
	}
	return word
}
