package fabclient

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
)

const bookUsage = "usage: fab book [list [--hosts | --ended [--hours N] [--json]]] [--client-root DIR]\n" +
	"       fab book HOST --at TIME --hours N --purpose 'cards=C,C TEXT' [--cores N [--fixed]] [--mem-gb N]   (a round for a later hour)\n" +
	"       fab book HOST --hours N --cores N [--fixed] [--mem-gb N [--unit U,U]] [--prio P] [--purpose 'cards=C,C TEXT'] [--holder NAME] [--started]\n" +
	"       fab book HOST --hours N --whole WHY [--start now|drained] [--prio P] [--purpose TEXT] [--holder NAME] [--started]\n" +
	"       fab book HOST end (--id B | --holder NAME) [--force --why TEXT] [--by NAME]\n" +
	"       fab book HOST yield --id B --why TEXT [--by NAME]\n" +
	"       fab book HOST started [--id B | --holder NAME] [--unit U,U]\n" +
	"       fab book HOST touch [--id B | --holder NAME] --why TEXT\n" +
	"       fab book HOST purpose [--id B] [--purpose TEXT | TEXT...]\n" +
	"touch says what a quiet run is (it loads the node too little to show): your booking then stands 12 h more as one with work,\n" +
	"  and you say it again after that. Only the booking's own seat can.\n" +
	"--unit U names the systemd units (or slice) the run's own programs are in when they run outside fab: what they hold of\n" +
	"  --mem-gb is then counted once, not kept from other jobs a second time.\n" +
	"--holder NAME books it for a seat or for a login (any seat of it). Seat bookings match the job's declared seat within the\n" +
	"  fleet, not proof of identity. Unlabelled jobs of the holder login also count.\n" +
	"  A job draws with fab test --booking ID: it runs on HOST, or waits for it.\n" +
	"--cores N is N CPUs (threads), as everywhere in fab. A booking is one of two kinds:\n" +
	"  flexible (no --fixed): the CPUs are yours when you need them; idle ones are lent to waiting jobs.\n" +
	"--at TIME is HH:MM, 3PM or 3:04PM (the next one), or 'YYYY-MM-DD HH:MM', in your own time zone. The round holds nothing\n" +
	"  until then and is a booking like any other from then; its card is refused to any other in its hours.\n" +
	"  fixed (--fixed): whole cores that cover N (16 CPUs = 8 two-thread cores, odd N rounds up), no other fab job on them\n" +
	"  once the run starts (--started, or `fab book HOST started` later). For a timing run:\n" +
	"  fab book HOST --hours 1 --cores 4 --fixed --started   then   fab test --booking ID -- CMD"

func wantsHelpArg(args []string) bool {
	if len(args) > 0 && args[0] == "help" {
		return true
	}
	for _, a := range args {
		if a == "--" {
			return false
		}
		if a == "-h" || a == "--help" {
			return true
		}
	}
	return false
}

func takeFlag(argv []string, name string) (value string, found bool, rest []string, err error) {
	rest = make([]string, 0, len(argv))
	prefix := name + "="
	for i := 0; i < len(argv); i++ {
		if argv[i] == "--" {
			rest = append(rest, argv[i:]...)
			break
		}
		if argv[i] == name {
			if i+1 >= len(argv) {
				return "", false, nil, fmt.Errorf("fab: %s needs a value", name)
			}
			value = argv[i+1]
			found = true
			i++
			continue
		}
		if v, ok := strings.CutPrefix(argv[i], prefix); ok {
			value = v
			found = true
			continue
		}
		rest = append(rest, argv[i])
	}
	return value, found, rest, nil
}

func hasFlag(argv []string, name string) (bool, []string) {
	found := false
	rest := make([]string, 0, len(argv))
	for i := 0; i < len(argv); i++ {
		if argv[i] == "--" {
			rest = append(rest, argv[i:]...)
			break
		}
		if argv[i] == name {
			found = true
			continue
		}
		rest = append(rest, argv[i])
	}
	if !found {
		return false, argv
	}
	return true, rest
}

type cliFlagSpec struct {
	usage        string
	unknownUsage bool
	errUsage     string
	bools        map[string]*bool
	strs         map[string]*string
	seen         map[string]*bool
	custom       func(name, eqVal string, hasEq bool, args []string, i *int) (bool, int)
	onPos        func(arg string) bool
}

func parseCLIFlags(args []string, spec cliFlagSpec) (bool, int) {
	failUnknown := func(a string) (bool, int) {
		if spec.unknownUsage {
			fmt.Fprintln(os.Stderr, spec.usage)
		} else {
			fmt.Fprintf(os.Stderr, "fab: unknown argument %q\n%s", a, spec.errUsage)
		}
		return true, 1
	}
	for i := 0; i < len(args); i++ {
		a := args[i]
		name, eqVal, hasEq := a, "", false
		if strings.HasPrefix(a, "--") {
			name, eqVal, hasEq = strings.Cut(a, "=")
		}
		if name == "-h" || name == "--help" {
			if hasEq {
				return failUnknown(a)
			}
			if strings.HasSuffix(spec.usage, "\n") {
				fmt.Print(spec.usage)
			} else {
				fmt.Println(spec.usage)
			}
			return true, 0
		}
		if spec.custom != nil {
			if handled, code := spec.custom(name, eqVal, hasEq, args, &i); handled {
				if code != 0 {
					return true, code
				}
				continue
			}
		}
		if dst, ok := spec.bools[name]; ok {
			if hasEq {
				return failUnknown(a)
			}
			*dst = true
			continue
		}
		if dst, ok := spec.strs[name]; ok {
			if hasEq {
				*dst = eqVal
			} else {
				if i+1 >= len(args) {
					fmt.Fprintf(os.Stderr, "fab: %s needs a value\n", name)
					return true, 1
				}
				i++
				*dst = args[i]
			}
			if s, ok := spec.seen[name]; ok {
				*s = true
			}
			continue
		}
		if strings.HasPrefix(a, "-") || spec.onPos == nil || !spec.onPos(a) {
			return failUnknown(a)
		}
	}
	return false, 0
}

func takeFlagValues(argv []string, names ...string) (map[string]string, []string, error) {
	vals := make(map[string]string, len(names))
	rest := argv
	for _, name := range names {
		v, _, next, err := takeFlag(rest, name)
		if err != nil {
			return nil, nil, err
		}
		if v != "" {
			vals[name] = v
		}
		rest = next
	}
	return vals, rest, nil
}

func replyReadAt(reply map[string]any) int64 {
	if moment := fabd.NumInt(reply["read_at"]); moment != 0 {
		return moment
	}
	return time.Now().Unix()
}

func nodeBinding(argv *[]string) (*fabd.Binding, error) {
	vals, rest, err := takeFlagValues(*argv, "--client-root", "--project")
	if err != nil {
		return nil, err
	}
	ownConnection, rest := hasFlag(rest, "--own-connection")
	*argv = rest
	b, err := fabd.Bind(vals["--client-root"])
	if err != nil {
		return nil, err
	}
	if vals["--project"] != "" {
		b.Project = vals["--project"]
	}
	if ownConnection && b.Gateway != nil {
		door := *b.Gateway
		door.NoMux = true
		b.Gateway = &door
	}
	return b, nil
}

func holdUntilEpoch(row map[string]any) int64 {
	if u, ok := fabd.NumIntOK(row["until"]); ok && u > 0 {
		return u
	}
	if ms, ok := fabd.NumIntOK(row["expires_ms"]); ok && ms > 0 {
		return ms / 1000
	}
	return 0
}

func maintAnswerErr(err error) int {
	if code, said := fabd.SaidUnchanged(err); said {
		return code
	}
	var refused *fabd.Refused
	if errors.As(err, &refused) {
		if refused.Code == "HOLD_NOT_YOURS" {
			fmt.Fprintf(os.Stderr, "fab maint: %s; unchanged\n", refused.Detail)
			return 3
		}
		fmt.Fprintf(os.Stderr, "fab: REFUSED %s\n", refused.Error())
		return fabd.ExitRefused
	}
	var un *fabd.Unreachable
	if errors.As(err, &un) {
		fmt.Fprintf(os.Stderr, "fab: no answer from fabd: %s\n", un.Error())
		return fabd.UnknownExit()
	}
	fmt.Fprintln(os.Stderr, err.Error())
	return 1
}

var utcMoment = regexp.MustCompile(`\d{4}-\d\d-\d\dT\d\d:\d\d:\d\dZ`)

func bookErr(err error) int {
	if code, said := fabd.SaidUnchanged(err); said {
		return code
	}
	var refused *fabd.Refused
	if errors.As(err, &refused) {
		// fabd says its hours in UTC; the reader gets them on their own clock.
		said := utcMoment.ReplaceAllStringFunc(refused.Detail, func(text string) string {
			t, err := time.Parse(time.RFC3339, text)
			if err != nil {
				return text
			}
			return readerClock(t.Unix())
		})
		fmt.Fprintf(os.Stderr, "fab: fab book: %s\n", said)
		return fabd.ExitRefused
	}
	return maintAnswerErr(err)
}

func endedBookLine(row map[string]any) string {
	notice := fabd.Str(row["notice"])
	if note := fabd.Str(row["notice_note"]); note != "" {
		notice += " (" + note + ")"
	}
	return fmt.Sprintf("ENDED %-10s %s book=%s holder=%s by=%s: %s [rule: %s] notice=%s",
		fabd.HoldNodeName(row), fabd.WhenSaidUTC(fabd.NumInt(row["ended_at"])), fabd.Str(row["book_id"]),
		fabd.Str(row["holder"]), fabd.Str(row["by"]), fabd.Str(row["why"]),
		fabd.Str(row["rule_says"]), notice)
}

func bookEnded(b *fabd.Binding, argv []string) int {
	asJSON, argv := hasFlag(argv, "--json")
	hoursText, hasHours, rest, err := takeFlag(argv, "--hours")
	if err != nil || len(rest) > 0 {
		fmt.Fprintln(os.Stderr, bookUsage)
		return 1
	}
	hours := 0
	if hasHours {
		n, perr := strconv.Atoi(strings.TrimSpace(hoursText))
		if perr != nil || n < 1 {
			fmt.Fprintln(os.Stderr, "fab book list --ended: --hours takes a whole number of hours from 1")
			return 1
		}
		hours = n
	}
	reply, err := fabd.NodeHolds(b, true, hours)
	if err != nil {
		return maintAnswerErr(err)
	}
	if asJSON {
		// The whole answer: the bookings in force, those for a later hour and the ended ones, each with its purpose.
		if err := json.NewEncoder(os.Stdout).Encode(reply); err != nil {
			fmt.Fprintln(os.Stderr, "fab book list --ended: "+err.Error())
			return 1
		}
		return 0
	}
	ended, _ := reply["ended"].([]any)
	for _, one := range ended {
		row, _ := one.(map[string]any)
		fmt.Println(endedBookLine(row))
	}
	if len(ended) == 0 {
		fmt.Println("no booking ended in that window")
	}
	return 0
}

func bookList(b *fabd.Binding, argv []string) int {
	if len(argv) > 1 && argv[1] == "--ended" {
		return bookEnded(b, argv[2:])
	}
	hostsOnly := len(argv) > 1 && argv[1] == "--hosts"
	if len(argv) > 2 || (len(argv) == 2 && !hostsOnly) {
		fmt.Fprintln(os.Stderr, bookUsage)
		return 1
	}
	reply, err := fabd.NodeHolds(b, false, 0)
	if err != nil {
		return maintAnswerErr(err)
	}
	holds, _ := reply["holds"].([]any)
	displaced, _ := reply["displaced"].([]any)
	moment := replyReadAt(reply)
	said := false
	for _, one := range holds {
		row, _ := one.(map[string]any)
		book, ok := row["book"].(map[string]any)
		if !ok {
			continue
		}
		said = true
		node := fabd.HoldNodeName(row)
		if hostsOnly {
			fmt.Println(node)
		} else {
			fmt.Println(fabd.FormatBookLine(node, holdUntilEpoch(row), moment, book))
		}
	}
	if hostsOnly {
		return 0
	}
	for _, one := range displaced {
		row, _ := one.(map[string]any)
		book, _ := row["book"].(map[string]any)
		node := fabd.HoldNodeName(row)
		said = true
		fmt.Printf("DISPLACED %-7s %-8s holder=%s book=%s: back when %s's current record ends, unless that is after %s\n",
			node, fabd.Str(book["state"]), fabd.Str(book["holder"]), fabd.Str(book["id"]),
			node, fabd.WhenSaidUTC(holdUntilEpoch(row)))
	}
	planned, _ := reply["planned"].([]any)
	if !said {
		fmt.Println("no nodes booked")
	}
	for _, line := range plannedLines(planned) {
		fmt.Println(line)
	}
	return 0
}

// readerClock is a moment as the reader's own clock says it.
func readerClock(epoch int64) string { return time.Unix(epoch, 0).Format("Mon 3:04 PM MST") }

// plannedAt reads --at in the reader's time zone; a time of day alone is the next one.
func plannedAt(text string, now time.Time) (int64, bool) {
	word := strings.ToUpper(strings.TrimSpace(text))
	word = strings.ReplaceAll(strings.ReplaceAll(word, " AM", "AM"), " PM", "PM")
	if t, err := time.ParseInLocation("2006-01-02 15:04", word, now.Location()); err == nil {
		return t.Unix(), true
	}
	for _, layout := range []string{"15:04", "3:04PM", "3PM"} {
		if t, err := time.Parse(layout, word); err == nil {
			next := time.Date(now.Year(), now.Month(), now.Day(), t.Hour(), t.Minute(), 0, 0, now.Location())
			if !next.After(now) {
				next = next.AddDate(0, 0, 1)
			}
			return next.Unix(), true
		}
	}
	return 0, false
}

// plannedLines lists the rounds booked for a later hour, by node and card and then by hour. They start with PLANNED, not BOOKED:
// whoever reads BOOKED lines takes each for a booking in force.
func plannedLines(rows []any) []string {
	var lines []string
	for _, one := range rows {
		row, _ := one.(map[string]any)
		book, _ := row["book"].(map[string]any)
		var cards []string
		for _, word := range strings.Fields(fabd.Str(book["purpose"])) {
			if named, ok := strings.CutPrefix(word, "cards="); ok {
				cards = append(cards, named)
			}
		}
		at := fabd.NumInt(book["at"])
		lines = append(lines, fmt.Sprintf("PLANNED %s cards=%s  %d\x00%s to %s  holder=%s book=%s  purpose: %s",
			fabd.HoldNodeName(row), strings.Join(cards, ","), at, readerClock(at), readerClock(holdUntilEpoch(row)),
			fabd.Str(book["holder"]), fabd.Str(book["id"]), fabd.Str(book["purpose"])))
	}
	sort.Strings(lines)
	for i, line := range lines {
		head, rest, _ := strings.Cut(line, "\x00")
		lines[i] = head[:strings.LastIndex(head, " ")+1] + rest
	}
	return lines
}

func cmdBook(args []string) int {
	if wantsHelpArg(args) {
		fmt.Println(bookUsage)
		return 0
	}
	argv := append([]string(nil), args...)
	b, err := nodeBinding(&argv)
	if err != nil {
		fmt.Fprintln(os.Stderr, err.Error())
		return 1
	}
	if len(argv) == 0 || argv[0] == "list" {
		return bookList(b, argv)
	}
	if strings.HasPrefix(argv[0], "-") {
		fmt.Fprintln(os.Stderr, "fab book: name the node first ("+bookUsage+")")
		return 1
	}
	host := argv[0]
	if len(argv) > 1 && (argv[1] == "end" || argv[1] == "yield") {
		verb := argv[1]
		vals, rest, err := takeFlagValues(argv[2:], "--id", "--why", "--by", "--holder")
		if err != nil {
			fmt.Fprintln(os.Stderr, "fab book: "+err.Error()+" ("+bookUsage+")")
			return 1
		}
		force, rest := hasFlag(rest, "--force")
		if vals["--id"] == "" && len(rest) == 1 && !strings.HasPrefix(rest[0], "-") {
			vals["--id"], rest = rest[0], nil
		}
		if len(rest) > 0 {
			fmt.Fprintln(os.Stderr, "fab book: "+verb+" takes a booking id (--id B or B), --holder NAME, --force, --why TEXT and --by NAME ("+bookUsage+")")
			return 1
		}
		if verb == "yield" && (vals["--id"] == "" || vals["--why"] == "") {
			fmt.Fprintln(os.Stderr, "fab book: yield names the booking it judged and why: fab book "+host+" yield --id B --why TEXT ("+bookUsage+")")
			return 1
		}
		fields := map[string]any{}
		for _, k := range []string{"id", "why", "by", "holder"} {
			if v := vals["--"+k]; v != "" {
				fields[k] = v
			}
		}
		if force {
			if verb == "yield" {
				fmt.Fprintln(os.Stderr, "fab book: yield takes no --force: it ends nothing ("+bookUsage+")")
				return 1
			}
			fields["force"] = true
		}
		reply, err := fabd.NodeBook(b, host, verb, fields)
		if err != nil {
			return bookErr(err)
		}
		book, _ := reply["book"].(map[string]any)
		if verb == "yield" {
			fmt.Printf("fab book: %s's booking of %s (book=%s) gave its cores back to fleet work and stays until %s\n",
				fabd.Str(book["holder"]), host, fabd.Str(book["id"]), fabd.WhenSaidUTC(holdUntilEpoch(reply)))
			return 0
		}
		if fabd.Truthy(reply["displaced"]) {
			fmt.Printf("fab book: %s's displaced booking of %s (book=%s) ended; the record on %s now is not a booking and stays\n",
				fabd.Str(book["holder"]), host, fabd.Str(book["id"]), host)
		} else {
			fmt.Printf("fab book: %s's booking of %s (book=%s) ended; %s takes new placement again\n",
				fabd.Str(book["holder"]), host, fabd.Str(book["id"]), host)
		}
		return 0
	}
	if len(argv) > 1 && argv[1] == "started" {
		fields, rest, err := whichBooking(argv[2:])
		units := ""
		if err == nil {
			units, _, rest, err = takeFlag(rest, "--unit")
		}
		if err != nil || len(rest) > 0 {
			fmt.Fprintln(os.Stderr, "fab book: started takes only --id B or --holder NAME, and --unit U,U ("+bookUsage+")")
			return 1
		}
		if units != "" {
			fields["units"] = strings.Split(units, ",")
		}
		reply, err := fabd.NodeBook(b, host, "started", fields)
		if err != nil {
			return bookErr(err)
		}
		book, _ := reply["book"].(map[string]any)
		if lent, was_lent := reply["lent_back"].([]any); was_lent {
			// The booking had lent its cores to queued work: started took them back, and the jobs already
			// there owe them — they run out, no new job takes them (engine booking_loan::end_yield).
			var ids []string
			for _, j := range lent {
				if m, ok := j.(map[string]any); ok {
					ids = append(ids, fabd.Str(m["job"]))
				}
			}
			jobs := "no job stood on them"
			if len(ids) > 0 {
				jobs = strings.Join(ids, ", ") + " keep running and owe them"
			}
			fmt.Printf("fab book: %s's booking of %s (book=%s) marked started; it had lent its cores to queued work: %s, and no new job takes them\n",
				fabd.Str(book["holder"]), host, fabd.Str(book["id"]), jobs)
		} else {
			fmt.Printf("fab book: %s's booking of %s (book=%s) marked started. A run that shows no work is still released, as a hold without work: say what runs, fab book %s touch --id %s --why 'WHAT RUNS'\n",
				fabd.Str(book["holder"]), host, fabd.Str(book["id"]), host, fabd.Str(book["id"]))
		}
		fixedCoresSaid(host, book)
		return 0
	}
	if len(argv) > 1 && argv[1] == "touch" {
		fields, rest, err := whichBooking(argv[2:])
		why := ""
		if err == nil {
			why, _, rest, err = takeFlag(rest, "--why")
		}
		if err != nil || len(rest) > 0 {
			fmt.Fprintln(os.Stderr, "fab book: touch takes only --why, --id B or --holder NAME ("+bookUsage+")")
			return 1
		}
		if strings.TrimSpace(why) == "" {
			fmt.Fprintln(os.Stderr, "fab book: touch needs --why, what uses "+host+" outside fab: fab book "+host+" touch --why 'model refill over nc'")
			return 1
		}
		fields["why"] = why
		reply, err := fabd.NodeBook(b, host, "touch", fields)
		if err != nil {
			return bookErr(err)
		}
		book, _ := reply["book"].(map[string]any)
		fmt.Printf("fab book: %s touched for %s (book=%s, %s until %s)\n",
			host, fabd.Str(book["holder"]), fabd.Str(book["id"]),
			fabd.Str(book["state"]), fabd.WhenSaidUTC(holdUntilEpoch(reply)))
		return 0
	}
	if len(argv) > 1 && argv[1] == "purpose" {
		id, _, rest, err := takeFlag(argv[2:], "--id")
		if err != nil {
			fmt.Fprintln(os.Stderr, "fab book: "+err.Error()+" ("+bookUsage+")")
			return 1
		}
		purpose, hasPurpose, rest, err := takeFlag(rest, "--purpose")
		if err != nil {
			fmt.Fprintln(os.Stderr, "fab book: "+err.Error()+" ("+bookUsage+")")
			return 1
		}
		for _, w := range rest {
			if strings.HasPrefix(w, "-") {
				fmt.Fprintf(os.Stderr, "fab book: unknown flag %q (%s)\n", w, bookUsage)
				return 1
			}
		}
		if hasPurpose && len(rest) > 0 {
			fmt.Fprintln(os.Stderr, "fab book: purpose takes [--id B] and --purpose TEXT or positional text ("+bookUsage+")")
			return 1
		}
		if !hasPurpose && len(rest) > 0 {
			purpose = strings.Join(rest, " ")
			hasPurpose = true
		}
		if !hasPurpose {
			fmt.Fprintln(os.Stderr, "fab book: purpose needs text: fab book "+host+" purpose [--id B] 'cards=C,C TEXT'")
			return 1
		}
		fields := map[string]any{"purpose": purpose}
		if id != "" {
			fields["id"] = id
		}
		reply, err := fabd.NodeBook(b, host, "purpose", fields)
		if err != nil {
			return bookErr(err)
		}
		book, _ := reply["book"].(map[string]any)
		shown := fabd.Str(book["purpose"])
		if shown == "" {
			shown = purpose
		}
		fmt.Printf("fab book: %s's booking of %s (book=%s) purpose updated: %s\n",
			fabd.Str(book["holder"]), host, fabd.Str(book["id"]), shown)
		return 0
	}
	return bookSet(b, host, argv[1:])
}

// whichBooking takes the words that name one of a node's bookings: --id B, or --holder NAME. With neither, fabd takes the
// caller's own and refuses, listing the ids, where it has none or several.
func whichBooking(argv []string) (map[string]any, []string, error) {
	vals, rest, err := takeFlagValues(argv, "--id", "--holder")
	fields := map[string]any{}
	for flag, v := range vals {
		fields[strings.TrimPrefix(flag, "--")] = v
	}
	return fields, rest, err
}

// fixedCoresSaid names both counts. Started fixed cores run Fab jobs naming
// the booking; work outside Fab pins itself to the same CPUs.
func fixedCoresSaid(host string, book map[string]any) {
	whole := fabd.NumInt(book["fixed"])
	if whole == 0 {
		return
	}
	both := fmt.Sprintf("%d CPUs = %d whole cores", fabd.NumInt(book["cores"]), whole)
	if cpus := fabd.Str(book["fixed_cpus"]); cpus != "" {
		fmt.Printf("  FIXED: %s (CPU %s of %s): reserved for this booking until it ends\n", both, cpus, host)
		if id := fabd.Str(book["id"]); id != "" {
			fmt.Printf("  Use them in Fab: fab test --booking %s -- CMD\n", id)
		}
		fmt.Printf("  For work outside Fab: taskset -c %s CMD\n", cpus)
	} else {
		fmt.Printf("  FIXED: %s of %s from its start\n", both, host)
	}
}

func bookSet(b *fabd.Binding, host string, rest []string) int {
	started, rest := hasFlag(rest, "--started")
	fixed, rest := hasFlag(rest, "--fixed")
	vals, rest, err := takeFlagValues(rest, "--hours", "--prio", "--cores", "--mem-gb", "--start", "--purpose", "--holder", "--whole", "--unit", "--at")
	if err != nil {
		fmt.Fprintln(os.Stderr, err.Error())
		return 1
	}
	if len(rest) > 0 {
		fmt.Fprintln(os.Stderr, "fab book: one node at a time, no other words ("+bookUsage+")")
		return 1
	}
	hoursText, prioText := vals["--hours"], vals["--prio"]
	hours, herr := strconv.Atoi(strings.TrimSpace(hoursText))
	if herr != nil || hours < 1 {
		fmt.Fprintf(os.Stderr, "fab: fab book: --hours must be a whole number of hours (got '%s'): fab book %s --hours 4\n", hoursText, host)
		return fabd.ExitRefused
	}
	prio := 0
	if prioText != "" {
		if prio, herr = strconv.Atoi(strings.TrimSpace(prioText)); herr != nil {
			fmt.Fprintln(os.Stderr, "fab book: --prio must be a whole number (got '"+prioText+"')")
			return 1
		}
	}
	fields := map[string]any{"hours": hours, "prio": prio}
	for _, name := range []string{"start", "purpose", "holder", "whole"} {
		if v := vals["--"+name]; v != "" {
			fields[name] = v
		}
	}
	if units := vals["--unit"]; units != "" {
		fields["units"] = strings.Split(units, ",")
	}
	if started {
		fields["started"] = true
	}
	if fixed {
		fields["fixed"] = true
	}
	at := int64(0)
	if text := vals["--at"]; text != "" {
		var ok bool
		if at, ok = plannedAt(text, time.Now()); !ok {
			fmt.Fprintf(os.Stderr, "fab book: --at is HH:MM, 3PM, 3:04PM or 'YYYY-MM-DD HH:MM' (got '%s')\n", text)
			return 1
		}
		fields["at"] = at
	}
	for _, opt := range []struct {
		flag, field, unit string
	}{
		{"--cores", "cores", "CPUs"},
		{"--mem-gb", "mem_gb", "GiB"},
	} {
		if text := vals[opt.flag]; text != "" {
			n, nerr := strconv.Atoi(strings.TrimSpace(text))
			if nerr != nil || n < 1 {
				fmt.Fprintf(os.Stderr, "fab book: %s must be a whole number of %s from 1 (got '%s')\n", opt.flag, opt.unit, text)
				return 1
			}
			fields[opt.field] = n
		}
	}
	reply, err := fabd.NodeBook(b, host, "set", fields)
	if err != nil {
		return bookErr(err)
	}
	book, _ := reply["book"].(map[string]any)
	state := fabd.Str(book["state"])
	if at > 0 {
		// A fabd that does not know --at books at once: say so, never call that a planned round.
		if fabd.NumInt(book["at"]) != at {
			fmt.Fprintf(os.Stderr, "fab book: this fabd does not know --at and booked %s NOW: fab book %s end --id %s\n", host, host, fabd.Str(book["id"]))
			return 1
		}
		fmt.Printf("fab book: %s planned for %s, %s to %s (book=%s)\n  it holds nothing until then, and is a booking like any other from then\n  take it back: fab book %s end --id %s\n",
			host, fabd.Str(book["holder"]), readerClock(at), readerClock(holdUntilEpoch(reply)), fabd.Str(book["id"]), host, fabd.Str(book["id"]))
		if note := fabd.Str(reply["holder_note"]); note != "" {
			fmt.Println("  " + note)
		}
		return 0
	}
	fmt.Printf("fab book: %s booked for %s, %dh at prio %d (book=%s), %s\n",
		host, fabd.Str(book["holder"]), hours, prio, fabd.Str(book["id"]), state)
	if note := fabd.Str(reply["holder_note"]); note != "" {
		fmt.Println("  " + note)
	}
	if started {
		fmt.Println("  marked started: its run began with the booking")
	}
	cores, gb := fabd.NumInt(book["cores"]), fabd.NumInt(book["mem_gb"])
	if cores > 0 && !fixed {
		fmt.Printf("  %d CPUs of %s are yours when you need them; idle ones are lent to waiting jobs (--fixed keeps them apart, for timing runs)\n", cores, host)
	}
	fixedCoresSaid(host, book)
	if asked, _ := fields["cores"].(int); fixed && int64(asked) != int64(cores) {
		fmt.Printf("  you asked %d CPUs: whole cores round that up to %d\n", asked, cores)
	}
	if fixed && !started {
		fmt.Printf("  fab lends them while they idle until you say fab book %s started --id %s, which names the CPUs\n", host, fabd.Str(book["id"]))
	}
	if gb > 0 {
		// Memory is never lent (engine/admission_terms.rs takes the UNHELD part off free headroom), so the lent sentence
		// is --fixed's alone; without it the booking is a hold on headroom and nothing else.
		if fixed {
			fmt.Printf("  %d GiB of %s's memory leave fab's placement from now on: it counts free memory as at most its RAM less them\n", gb, host)
		} else {
			fmt.Printf("  %d GiB of %s's memory are a hold on its free headroom: fab counts free memory as at most its RAM less them\n", gb, host)
		}
	}
	if units, _ := book["units"].([]any); gb > 0 && len(units) == 0 {
		fmt.Printf("  a server outside fab holds it? name its unit, or its memory is kept twice: fab book %s started --id %s --unit NAME.service\n", host, fabd.Str(book["id"]))
	}
	// The full booking carries cards_only; zero cores and memory alone can mean a whole node.
	booking, _ := reply["booking"].(map[string]any)
	cardsOnly, _ := booking["cards_only"].(bool)
	if cardsOnly {
		fmt.Println("  cards only: no CPU or memory reserved; Fab can still place jobs here")
	}
	if cores > 0 || gb > 0 || cardsOnly {
		if cores > 0 {
			fmt.Println("  running jobs stay, and the cores they free are not given out again past the booking")
		} else {
			fmt.Println("  running jobs stay")
		}
		fmt.Printf("  ACTIVE now, until %s\n", fabd.WhenSaidUTC(holdUntilEpoch(reply)))
		fmt.Printf("  end it early: fab book %s end --id %s\n", host, fabd.Str(book["id"]))
		return 0
	}
	fmt.Printf("  new placement on %s is refused from now on (DRAINING and ACTIVE both block it)\n", host)
	fmt.Println("  whole: fab lends none of it, idle or not; it ends with its hours or when you end it")
	jobs, _ := reply["jobs"].([]any)
	if len(jobs) == 0 {
		fmt.Printf("  running on %s now: no fab job\n", host)
	} else {
		fmt.Printf("  running on %s now (fab book never kills a job):\n", host)
		for _, job := range jobs {
			fmt.Printf("    %s\n", fabd.Str(job))
		}
	}
	fmt.Printf("  jobs queued on %s: a movable one is placed elsewhere, a pinned one waits out the booking\n", host)
	if state == "ACTIVE" {
		if len(jobs) > 0 {
			fmt.Printf("  ACTIVE now, %d jobs still run here, until %s\n", len(jobs), fabd.WhenSaidUTC(holdUntilEpoch(reply)))
		} else {
			fmt.Printf("  ACTIVE now, until %s\n", fabd.WhenSaidUTC(holdUntilEpoch(reply)))
		}
	} else {
		fmt.Printf("  ACTIVE once %s runs no fab job, and the %dh count from then; still busy at %s, the booking ends\n",
			host, hours, fabd.WhenSaidUTC(fabd.NumInt(reply["drain_until"])))
	}
	fmt.Printf("  end it early: fab book %s end --id %s\n", host, fabd.Str(book["id"]))
	return 0
}
