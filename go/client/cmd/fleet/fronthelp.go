package main

// Discovery reads the same route table and compiled handler catalog as dispatch
// and `routes check`. It never connects or loads a key.
import (
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"

	"github.com/akapug/fleet/client/internal/commandhelp"
)

const clientUsage = `usage: fleetc VERB [flags]
  version | source-tree | ping | hook
  session-whoami | identity-add | identity-reconcile | identity-revoke
  settings | settings-get | settings-get-many | settings-version | settings-set
  settings-revert | settings-snapshot | settings-effective | settings-explain | settings-stamped
  events-append | events-tail | chat | map | roots | team | pause | cli | owner
  routes check | which PRODUCT WORD... | help PRODUCT [--all] | handlers | diagnose PRODUCT WORD...
  routes notyet [--json] | unbuilt [--json]  what a release does not serve, and what it routes but cannot serve
  routes help-catalog [--uncached]     raw/parser and rendered help census, offline

fleetc is the transport client. fleet, fab, land and lab are product fronts;
each front's --help lists only its own route catalog. Help does not contact a service.
Authenticated calls require the caller's own key (--key-file or FLEETD_KEY_FILE).
`

func rootHelp(args []string) bool {
	return len(args) == 1 && slices.Contains([]string{"help", "-h", "--help"}, args[0])
}

// nativeReadHelp selects only bare help for the bundled read client. That client
// still owns supported leaves, usage and unsupported/mutation refusals. Selectors,
// flags and literal -- keep their existing route, including the legacy writer.
func nativeReadHelp(product string, args []string) bool {
	if product != "fab" || len(args) < 2 || len(args) > 3 ||
		args[0] != "task" && args[0] != "work" || !rootHelp(args[len(args)-1:]) {
		return false
	}
	return len(args) == 2 || !strings.HasPrefix(args[1], "-")
}

// Native read help and the census use the existing domain/script owner, not
// the mere presence of a longer route. Execution availability is unchanged.
func (table *routeTable) nativeReadHelp(product string, args []string) bool {
	if !nativeReadHelp(product, args) {
		return false
	}
	verb, _ := table.route(product, args)
	if verb == "fab task standdown" || verb == "fab task place" || verb == "fab task mirror" {
		// These leaves are served by the kept client, not by fabc's legacy task parser.
		return false
	}
	if verb == "fab work clone" {
		return false
	}
	_, domain := table.domainOf(product, args)
	_, script := table.Scripts[verb]
	return !script && (domain.Prefix == "" || domain.Prefix == product+" "+args[0])
}

// Only an explicitly command-only domain can diagnose an extra word locally.
// Retired spellings still belong to its native owner: the bundled explanation
// cache derives their names from that owner's tables, never from typo guesses.
// A single-binary/older bundle without this provenance keeps the original path.
func (table *routeTable) unknownSubcommand(release, verb string, args []string) bool {
	if asksHelp(args) {
		args = helpless(args)
	}
	at := len(strings.Fields(verb)) - 1
	if verb == "" || table.Routes[verb] != routeNew || len(args) <= at || strings.HasPrefix(args[at], "-") || rootHelp(args[at:]) {
		return false
	}
	if frontParsesWords(verb) {
		return false
	}
	for _, domain := range table.Domains {
		if domain.Prefix != verb || !domain.Subcommands {
			continue
		}
		cache := readHelpCache(release)
		if cache.Declined == nil {
			return false
		}
		word := verb + " " + args[at]
		// The parser's accepted help subjects also belong to its owner, even
		// when execution still uses the registered parent route.
		return cache.Pages[word] == "" && !slices.Contains(cache.Declined, word)
	}
	return false
}

func compiledHandlers() map[string][]string {
	out := map[string][]string{"front": {}, "fab": {}, "native": {}}
	for verb := range routeHandlers {
		out["front"] = append(out["front"], verb)
	}
	for verb := range frontEntrances {
		out["front"] = append(out["front"], verb)
	}
	for verb := range fabVerbs {
		out["fab"] = append(out["fab"], verb)
	}
	for verb := range nativeComputeVerbs {
		out["native"] = append(out["native"], verb)
	}
	for _, verbs := range out {
		slices.Sort(verbs)
	}
	return out
}

// nativeRoute is a handler reachable by this release, not a claim inferred from
// a route's "new" label alone. The fab transport must actually be present too.
func nativeRoute(release, verb string) bool {
	if frontEntrances[verb] {
		return true
	}
	if _, ok := routeHandlers[verb]; ok {
		return true
	}
	if fabVerbs[verb] || nativeCompute(verb) {
		info, err := os.Stat(filepath.Join(release, fabcBinary))
		return err == nil && info.Mode().IsRegular() && info.Mode()&0111 != 0
	}
	return false
}

func routeStatus(table *routeTable, release, verb string) string {
	if table.Routes[verb] == routeNew && nativeRoute(release, verb) {
		return "moved"
	}
	if table.Routes[verb] == routeNew {
		return "unmoved: no compiled handler in this build"
	}
	return "unmoved: not in fleet 0.1 yet"
}

// allHelp is `--help --all` (or `help --all`): the whole catalog, unmoved commands included.
func allHelp(args []string) bool {
	return len(args) == 2 && rootHelp(args[:1]) && args[1] == "--all"
}

var seatWordsNotVerbs = map[string]bool{
	"helper": true, "remint": true, "smoke": true,
	"shout": true, "idle-dispatch": true, "identity-enroll": true,
	"identity-revoke": true, "identity-enforce": true, "families": true,
	"fleet-home": true, "handoff": true, "help": true,
	"info": true, "show": true, "pane": true,
	"panes": true, "runtime": true, "usage": true,
	"wake": true, "cred-follow": true, "lifecycle": true,
	"rotate-check": true, "hold": true, "drydock": true,
	"screen": true, "reassign": true, "unblock": true,
	"inspect": true, "retire-deny": true, "place": true,
	"migrate": true, "reseed": true, "retitle": true,
	"cubicles": true, "orca-launch": true, "adopt": true,
}

// catalog is every command routes.json registers for product, with its status: moved or why not, and an alias's target.
func catalog(table *routeTable, release, product string) map[string]string {
	rows := map[string]string{}
	for verb := range table.Routes {
		if verb == product || strings.HasPrefix(verb, product+" ") {
			if word, ok := strings.CutPrefix(verb, "fleet seat "); ok && seatWordsNotVerbs[word] {
				continue
			}
			rows[verb] = routeStatus(table, release, verb)
		}
	}
	for spelling := range table.NotYet {
		if (spelling == product || strings.HasPrefix(spelling, product+" ")) && !strings.Contains(spelling, " -") {
			rows[spelling] = "unmoved: not in fleet 0.1 yet"
		}
	}
	for spelling := range table.Retired {
		if (spelling == product || strings.HasPrefix(spelling, product+" ")) && !strings.Contains(spelling, " -") {
			rows[spelling] = "retired"
		}
	}
	for alias, target := range table.Aliases {
		if alias != product && !strings.HasPrefix(alias, product+" ") || len(target) == 0 {
			continue
		}
		if slices.Equal(target, []string{"fab", "gate"}) {
			continue
		}
		verb, _ := table.route(target[0], target[1:])
		rows[alias] = routeStatus(table, release, verb) + "; alias for " + strings.Join(target, " ")
	}
	return rows
}

var updateWordsOnPath = func(word string) bool { _, err := exec.LookPath(word); return err == nil }

const helpFooter = "\nMoved means a registered native handler, not that every argument shape has moved.\nUnmoved commands are not in fleet 0.1 yet: each answers so, and `fleet routes notyet` lists them.\nA command routed here with no handler is a table bug, not a working verb: `fleet routes unbuilt` lists those.\nUnlisted commands may be typos or unavailable here; they are not claimed as unmoved.\nHelp is local: no daemon, credentials, or provider calls.\n"

// productHelp is `PRODUCT --help`: the commands this build serves, grouped by the word after the product (what they act on), then
// one line counting the registered commands it does not serve and naming `--help --all`, which lists them. Most of the catalog is
// unmoved, and listing each one as a peer of a served verb buried the served ones (fleet/naive-r7: about 180 lines on a try copy).
func productHelp(table *routeTable, release, product string) string {
	rows := catalog(table, release, product)
	groups := map[string][]string{}
	unserved := 0
	for verb, status := range rows {
		if !strings.HasPrefix(status, "moved") {
			unserved++
			continue
		}
		word := strings.TrimPrefix(verb, product)
		if fields := strings.Fields(word); len(fields) > 0 {
			word = fields[0]
		}
		groups[word] = append(groups[word], verb)
	}
	// A word with one command and nothing under it is a verb of its own, not a group: those list together, last.
	var names, single []string
	for word, verbs := range groups {
		if len(verbs) == 1 && (verbs[0] == product+" "+word || verbs[0] == product) {
			single = append(single, verbs[0])
			continue
		}
		names = append(names, word)
	}
	slices.Sort(names)
	slices.Sort(single)
	var out strings.Builder
	fmt.Fprintf(&out, "usage: %s VERB [args]\n%s commands this build serves, by what they act on (routes.json + compiled handlers; each answers --help):\n", product, product)
	if len(rows) == 0 {
		out.WriteString("  No commands registered for this product in this build.\n")
	} else if len(names)+len(single) == 0 {
		out.WriteString("  None is served in this build.\n")
	}
	// Every row here is served, so the page carries no per-row status: a tag on every line said nothing (naive r9). An alias says
	// what it stands for.
	row := func(verb string) {
		if note := strings.TrimPrefix(strings.TrimPrefix(rows[verb], "moved"), "; "); note != "" {
			fmt.Fprintf(&out, "  %-32s (%s)\n", verb, note)
			return
		}
		fmt.Fprintf(&out, "  %s\n", verb)
	}
	for _, word := range names {
		fmt.Fprintf(&out, " %s:\n", word)
		slices.Sort(groups[word])
		for _, verb := range groups[word] {
			row(verb)
		}
	}
	if len(single) > 0 {
		if len(names) > 0 {
			out.WriteString(" other:\n")
		}
		for _, verb := range single {
			row(verb)
		}
	}
	if unserved > 0 {
		fmt.Fprintf(&out, "%d more registered %s commands are not in fleet 0.1 yet: %s --help --all lists every command with its status.\n",
			unserved, product, product)
	}
	if product == "lab" && table.Routes["lab eval"] == routeNew && nativeRoute(release, "lab eval") {
		fmt.Fprintln(&out, "\n"+labUsage)
	}
	if product != "lab" {
		if updateWordsOnPath("fleet-upgrade") {
			out.WriteString("To update Fleet and Fab: fleet-upgrade (fleet-upgrade --help)\n")
		} else {
			out.WriteString("To update Fleet and Fab: fleet-upgrade is not on this machine's PATH; the release follower updates this machine (docs/running.md).\n")
		}
	}
	out.WriteString(howTo(table, release, product))
	out.WriteString(strings.Replace(helpFooter, "\nMoved means a registered native handler,", "\nEach command listed has a registered native handler here,", 1))
	return out.String()
}

// productHelpAll is `PRODUCT --help --all`: every registered command, served or not, each with its status.
func productHelpAll(table *routeTable, release, product string) string {
	rows := catalog(table, release, product)
	keys := make([]string, 0, len(rows))
	for verb := range rows {
		keys = append(keys, verb)
	}
	slices.Sort(keys)
	var out strings.Builder
	fmt.Fprintf(&out, "usage: %s VERB [args]\n%s commands in this build, served or not (routes.json + compiled handlers):\n", product, product)
	if len(keys) == 0 {
		out.WriteString("  No commands registered for this product in this build.\n")
	}
	for _, verb := range keys {
		fmt.Fprintf(&out, "  %-32s [%s]\n", verb, rows[verb])
	}
	out.WriteString(helpFooter)
	return out.String()
}

// movedNext is the next command for a spelling that has not moved: the verb's own help when the verb
// is served here, else the moved verbs under it, else the product's catalog. Never the spelling that failed:
// a remedy that names the call that just failed sends the reader round (fleet/naive5).
func movedNext(table *routeTable, release, product, verb, failed string) string {
	if routeStatus(table, release, verb) == "moved" {
		for _, next := range []string{verb + " --help", verb} {
			if next != failed {
				return verb + " is served here, in other spellings: try " + next + "."
			}
		}
	}
	under := movedUnder(table, release, verb)
	if len(under) == 0 {
		return product + " --help lists what has moved."
	}
	return "Moved under it: " + strings.Join(under, ", ") + " (each answers --help)."
}

// readCommand is the read this domain names: its bare verb (`fleet chat` is `fleet chat read`),
// else the one read it lists. The moved-domain refusal names that command. A catalog line does not.
func readCommand(table *routeTable, product string, words []string) string {
	_, domain := table.domainOf(product, words)
	if domain.Prefix == product {
		return ""
	}
	if domain.Bare != "" {
		return domain.Bare
	}
	if len(domain.Reads) == 1 {
		return domain.Reads[0]
	}
	return ""
}

// readingWords are the words a caller types to ask for a read: show, get, cat, list, ls, history. The table says what
// a group reads (readCommand); this says which of the caller's words is asking for it. A word outside it is a typo,
// and takes the nearest served spelling as before.
var readingWords = map[string]bool{"show": true, "get": true, "cat": true, "list": true, "ls": true, "history": true}

func readNext(table *routeTable, product string, words []string) string {
	read := readCommand(table, product, words)
	if read == "" {
		return ""
	}
	_, domain := table.domainOf(product, words)
	// The group's own words are not the caller's: `fleet chat` is words ["chat", ...] here.
	n := len(strings.Fields(domain.Prefix)) - 1
	for _, word := range words[max(n, 0):] {
		if readingWords[word] {
			return read
		}
	}
	return ""
}

// A word under the group that is itself a verb is not a room (`fleet chat read --room R`), one lone word keeps the
// nearest-spelling answer, and a word within the near-spelling distance of a served verb is a MISTYPED VERB, not a
// room: `fleet chat raed 7` keeps its own answer rather than being told to post, which would write where a read was
// meant (fleet-demobc-claude-32 on the first cut). Only a word no served verb is near is a room.
func roomTextNext(table *routeTable, product string, words []string) string {
	_, domain := table.domainOf(product, words)
	if domain.Prefix == "" {
		return ""
	}
	// The group's own words are not the caller's, as in readNext.
	rest := words[max(len(strings.Fields(domain.Prefix))-1, 0):]
	if _, post := table.Routes[domain.Prefix+" post"]; len(rest) < 2 || !post {
		return ""
	}
	var verbs []string
	for verb := range table.Routes {
		if tail, ok := strings.CutPrefix(verb, domain.Prefix+" "); ok {
			verbs = append(verbs, strings.SplitN(tail, " ", 2)[0])
		}
	}
	if commandhelp.Nearest(rest[0], verbs) != "" {
		return ""
	}
	return domain.Prefix + " post --room " + strings.Join(rest, " ")
}

// registeredLine is the refusal for a spelling the table names and this release does not serve.
// It keeps movedNext's remedy and, when that remedy does not already name it, the domain's read command.
func registeredLine(table *routeTable, release, product, verb string, words []string) string {
	body := movedNext(table, release, product, verb, product+" "+strings.Join(words, " "))
	if read := readCommand(table, product, words); read != "" && !strings.Contains(body, read) {
		body = "The read command is `" + read + "`. " + body
	}
	return fmt.Sprintf("%s: %q is registered but this spelling is not in fleet 0.1 yet. %s Nothing changed.\n",
		product, strings.Join(words, " "), body)
}

// movedUnder is every served verb under `verb`, sorted: `fleet store backup` and its siblings under `fleet store`.
func movedUnder(table *routeTable, release, verb string) []string {
	var under []string
	for routed := range table.Routes {
		if strings.HasPrefix(routed, verb+" ") && routeStatus(table, release, routed) == "moved" {
			under = append(under, routed)
		}
	}
	slices.Sort(under)
	return under
}

// groupHelpFor is the group help a diagnose call prints for an asked-for help: the routed verb when the words
// name it, or the prefix the words name when no route row covers the group itself. `fleet store` has served
// verbs but no bare route, so route() answers "" there; the group still deserves its listing (naive r12).
func groupHelpFor(table *routeTable, release, product string, words []string, verb string) string {
	if !asksHelp(words) {
		return ""
	}
	asked := product + " " + strings.Join(helpless(words), " ")
	if verb == asked {
		return groupHelp(table, release, verb)
	}
	if verb == "" {
		return groupHelp(table, release, asked)
	}
	return ""
}

// groupHelp answers help asked of a group this build does not serve itself but serves verbs under: its usage and those
// verbs, on stdout, exit 0. `fleet store --help` was refused as "has not moved" while every one of its verbs worked
// (fleet/naive-r8 task 10). -> "" when nothing under it is served, so the refusal stands.
func groupHelp(table *routeTable, release, verb string) string {
	under := movedUnder(table, release, verb)
	if len(under) == 0 {
		return ""
	}
	var out strings.Builder
	fmt.Fprintf(&out, "usage: %s VERB [args]\n%s commands this build serves (each answers --help):\n", verb, verb)
	for _, routed := range under {
		fmt.Fprintf(&out, "  %s\n", routed)
	}
	fmt.Fprintf(&out, "Any other spelling under %s is not in fleet 0.1 yet.\n", verb)
	return out.String()
}

// howTo is the fleet catalog's newcomer moves: asking and the done step, each listed only while its verb is served
// here, and where tasks live, listed while the table routes `fleet step` at all.
func howTo(table *routeTable, release, product string) string {
	if product != "fleet" {
		return ""
	}
	var out strings.Builder
	if routeStatus(table, release, "fleet chat dm") == "moved" {
		out.WriteString(askHowTo + "\n")
	}
	if routeStatus(table, release, "fleet chat meld") == "moved" {
		out.WriteString(doneHowTo + "\n")
	}
	if _, ok := table.Routes["fleet step"]; ok {
		out.WriteString(tasksHowTo + "\n")
	}
	if out.Len() == 0 {
		return ""
	}
	return "\n" + out.String()
}

// discovery handles these read-only routes verbs before any service. A directory build can explain itself without being
// installed.
func discovery(release string, args []string) bool {
	if len(args) == 1 && args[0] == "handlers" {
		json.NewEncoder(os.Stdout).Encode(compiledHandlers())
		return true
	}
	if len(args) < 2 || args[0] != "help" && args[0] != "diagnose" {
		return false
	}
	table, err := readRoutes(release)
	if err != nil {
		routeFail("%v", err)
	}
	product := args[1]
	if args[0] == "help" && len(args) == 2 {
		fmt.Print(productHelp(table, release, product))
		return true
	}
	if args[0] == "help" && len(args) == 3 && args[2] == "--all" {
		fmt.Print(productHelpAll(table, release, product))
		return true
	}
	if args[0] == "diagnose" {
		diagnose(table, release, product, args[2:])
	}
	return false
}

type servedUnderRow struct {
	typed  []string
	call   string
	idFlag string   // the flag a row id rides on, when the word's argument is a chat row id
	idTail []string // words appended after the id (thread's --full)
	drop   bool     // the words behind the typed word are not the call's: name the call alone
}

var servedUnderWords = []servedUnderRow{
	{typed: []string{"chat", "grep"}, call: "fleet chat search"},
	{typed: []string{"chat", "find"}, call: "fleet chat search"},
	{typed: []string{"chat", "withdraw"}, call: "fleet chat pending", idFlag: "--withdraw"},
	{typed: []string{"chat", "thread"}, call: "fleet chat read", idFlag: "--id", idTail: []string{"--full"}},
	{typed: []string{"chat", "inbox"}, call: "fleet chat read --dm"},
	{typed: []string{"chat", "log"}, call: "fleet chat read"},
	{typed: []string{"store", "find"}, call: "fleet store search"},
	{typed: []string{"mood"}, call: "fleet seat mood", drop: true},
	{typed: []string{"agents"}, call: "fleet seat list", drop: true},
	{typed: []string{"beacon"}, call: "fleet beacons", drop: true},
	// rights and lead name a call whose own last word is a PLACEHOLDER (PROJECT), not a value the caller fills.
	// The words typed behind them are not the call's, so they are dropped: "fleet lead fleet" must not be answered
	// "fleet team PROJECT fleet", which the server refuses.
	{typed: []string{"rights"}, call: "fleet team PROJECT", drop: true},
	{typed: []string{"lead"}, call: "fleet team PROJECT", drop: true},
}

// servedUnderVerb is the longest leading words of a call that this release serves: a table.Routes row, or an alias
// whose target is one. "" when none of them is, so the call is never named and the answer is as today.
func servedUnderVerb(table *routeTable, call string) string {
	words := strings.Fields(call)
	for n := len(words); n > 0; n-- {
		verb := strings.Join(words[:n], " ")
		if table.Routes[verb] != "" {
			return verb
		}
		if target, ok := table.Aliases[verb]; ok && len(target) > 0 && table.Routes[strings.Join(target, " ")] != "" {
			return verb
		}
	}
	return ""
}

// servedUnderCall names the call a typed word asks for, or "" when the word is no known word, its verb is not in
// table.Routes, or the call's own words carry a quote or backtick (which nearestHint shows as today). The words
// typed behind the word are put behind the call; a row id goes where the call takes it. Only the fleet front's
// words are these: a fab or lab call keeps its own answer.
func servedUnderCall(table *routeTable, product string, words []string) string {
	if product != "fleet" || len(words) == 0 {
		return ""
	}
	for _, row := range servedUnderWords {
		if len(words) < len(row.typed) || !slices.Equal(words[:len(row.typed)], row.typed) {
			continue
		}
		// A call is named only when its verb stands in the table: `fleet chat search` is named while the table
		// routes `fleet chat search`, else the answer is as today.
		if servedUnderVerb(table, row.call) == "" {
			continue
		}
		rest := words[len(row.typed):]
		for _, word := range rest {
			if strings.ContainsAny(word, "\"'`") {
				return ""
			}
		}
		if row.idFlag != "" {
			id := "ID" // the word alone: the id stays in the open place, so the call is still named
			if len(rest) > 0 {
				id = rest[0]
			}
			out := row.call + " " + row.idFlag + " " + id
			return strings.Join(append([]string{out}, row.idTail...), " ")
		}
		if row.drop {
			return row.call
		}
		if len(rest) == 0 {
			return row.call
		}
		return row.call + " " + strings.Join(rest, " ")
	}
	return ""
}

// nearestCommand derives command prefixes (including routeless groups) from the
// same served catalog as help. Keep a known parent fixed; descendants at any
// depth may identify an unambiguous placement. Compare only command words before
// flags, never a payload behind -- or arguments beyond a leaf.
func nearestCommand(table *routeTable, release, product string, args []string) string {
	if call := servedUnderCall(table, product, args); call != "" {
		return call
	}
	words := args
	if at := slices.IndexFunc(words, func(w string) bool { return w == "" || strings.HasPrefix(w, "-") }); at >= 0 {
		words = words[:at]
	}
	if len(words) == 0 {
		return ""
	}
	prefixes := map[string]bool{}
	for verb, status := range catalog(table, release, product) {
		parts := strings.Fields(verb)[1:]
		// A registered spelling (even an unmoved one) is not a typo.
		if len(parts) >= len(words) && slices.Equal(parts[:len(words)], words) {
			return ""
		}
		if !strings.HasPrefix(status, "moved") {
			continue
		}
		for n := 1; n <= len(parts); n++ {
			prefixes[strings.Join(parts[:n], " ")] = true
		}
	}
	known := 0
	for n := 1; n <= len(words); n++ {
		if !prefixes[strings.Join(words[:n], " ")] {
			break
		}
		known = n
	}
	if known == len(words) {
		return ""
	}
	parent := strings.Join(words[:known], " ")
	if parent != "" {
		parent += " "
	}
	var candidates []string
	for prefix := range prefixes {
		if strings.HasPrefix(prefix, parent) {
			candidates = append(candidates, strings.TrimPrefix(prefix, parent))
		}
	}
	word := strings.Join(words[known:], " ")
	if placement := placementMatch(word, candidates); placement != "" {
		return product + " " + parent + placement
	}
	if list := descriptionMatches(table, release, product, word); list != "" {
		return list
	}
	if next := commandhelp.Nearest(word, candidates); next != "" {
		return product + " " + parent + next
	}
	return ""
}

// placementMatch is the one served spelling the word is a suffix of, or the word itself when it is a served spelling;
// "" when the word is no spelling's suffix or several are (ambiguous, so nothing is named). This is the unambiguous
// placement leg of commandhelp.Nearest, read ahead of the description match so a word that IS a served spelling's
// suffix keeps its near spelling (`fleet freeze` → `fleet seat freeze`) rather than a description list.
func placementMatch(word string, candidates []string) string {
	if word == "" {
		return ""
	}
	placement := ""
	for _, candidate := range candidates {
		if candidate == word {
			return candidate
		}
		if strings.HasSuffix(candidate, " "+word) {
			if placement != "" && placement != candidate {
				return ""
			}
			placement = candidate
		}
	}
	return placement
}

// descriptionMatches lists the served verbs whose own one-line description holds `word`, for the unknown word no
// near spelling reaches. It reads each served verb's domain doc (routes.json `domains[].doc`; the dispatch
// projection strips it, so a build without the whole table simply lists none). Empty when no description holds the
// word, so the refusal names nothing rather than a wrong command.
func descriptionMatches(table *routeTable, release, product, word string) string {
	if word == "" {
		return ""
	}
	needle := strings.ToLower(word)
	var hits []string
	for verb, status := range catalog(table, release, product) {
		if !strings.HasPrefix(status, "moved") {
			continue
		}
		tail := strings.Fields(verb)
		if len(tail) < 2 {
			continue
		}
		_, domain := table.domainOf(product, tail[1:])
		if doc := strings.ToLower(domain.Doc); doc != "" && strings.Contains(doc, needle) {
			hits = append(hits, verb)
		}
	}
	if len(hits) == 0 {
		return ""
	}
	slices.Sort(hits)
	return fmt.Sprintf("verbs whose description holds `%s`: %s", word, strings.Join(hits, ", "))
}

func nearestHint(next string) {
	if next == "" {
		return
	}
	if strings.HasPrefix(next, descriptionListPrefix) {
		fmt.Fprintf(os.Stderr, "%s. Nothing changed; the suggested commands were not run.\n", next)
		return
	}
	fmt.Fprintf(os.Stderr, "Did you mean `%s`? Nothing changed; the suggested command was not run.\n", next)
}

// descriptionListPrefix is nearestHint's own shape for the list of verbs whose description holds a word: a list of
// verbs, not the one spelling a call meant.
const descriptionListPrefix = "verbs whose description holds `"

// jobVerbs are the verbs `fab job` serves, as fabc's own usage line names them (go/client/cmd/fabc/main.go:287). The
// group stands in routes.json as the one row `fab job`, so a verb typed without its group routes to nothing.
var jobVerbs = []string{"get", "show", "state", "wait", "log", "list", "cancel", "kill", "resize", "priority",
	"artifacts", "top", "reconcile"}

// wayOn is the call that does what these words ask, for a first word that routes to nothing of its own: a `fab job`
// verb typed without its group, and `submit`, the word helpers reach for where `fab test` stands. `asked` is whether
// the call asked help: then the group's own help is named, and a verb typed without a job id is named without one.
// nil when no word of this kind stands first.
func wayOn(words []string, asked bool) []string {
	if len(words) == 0 {
		return nil
	}
	var group, rest []string
	switch {
	case words[0] == "submit":
		group, rest = []string{"fab", "test"}, words[1:]
	case slices.Contains(jobVerbs, words[0]):
		group, rest = []string{"fab", "job"}, words
	default:
		return nil
	}
	if asked {
		return append(group, "--help")
	}
	return append(append([]string{}, group...), rest...)
}

// diagnose answers a call no handler here takes: an unknown word, or a registered verb whose spelling has no handler. It
// exits: 0 for registered help, 3 for unknown commands (even with --help) or non-help refusals. A not-yet spelling
// answers notYetLine, exit 2.
func diagnose(table *routeTable, release, product string, args []string) {
	words := table.spelledOut(product, args)
	commandWords := words
	if asksHelp(words) {
		// Help selects usage; it is not a command word, even before a typo.
		// Keep the original words for the diagnostic and the owner's help ask.
		commandWords = helpless(words)
	}
	verb, route := table.route(product, commandWords)
	if route == routeNotYet {
		answerNotYet(verb, words, table.NotYet[verb].Successor)
	}
	if route == routeRetired {
		answerRetired(verb, words, endRowPointer(verb, table.Retired[verb].Successor, words))
	}
	if group := groupHelpFor(table, release, product, words, verb); group != "" {
		fmt.Print(group)
		os.Exit(0)
	}
	// A group typed bare (`fleet store`) asks what it holds; it was answered "unknown command".
	if verb == "" && len(words) == 1 {
		if group := groupHelp(table, release, product+" "+words[0]); group != "" {
			fmt.Print(group)
			os.Exit(0)
		}
	}
	next := nearestCommand(table, release, product, commandWords)
	unknown := verb == "" || next != ""
	// A registered group is not a catch-all for unknown positional subverbs.
	// A leaf's arguments and flags keep their existing spelling diagnostic.
	if at := len(strings.Fields(verb)) - 1; verb != "" && len(commandWords) > at && !strings.HasPrefix(commandWords[at], "-") {
		rest := commandWords[at:]
		group := false
		for registered := range table.Routes {
			if strings.HasPrefix(registered, verb+" ") {
				group = true
				break
			}
		}
		known := false
		if !group {
			// Alias spellings register children `routes` does not carry (`fleet q goal`
			// rides the compat transport): they make the group too, and a child that
			// completes one is registered, not unknown.
			for alias := range table.Aliases {
				if !strings.HasPrefix(alias, verb+" ") {
					continue
				}
				group = true
				for i := len(rest); i >= 1 && !known; i-- {
					candidate := verb + " " + strings.Join(rest[:i], " ")
					if alias == candidate || strings.HasPrefix(alias, candidate+" ") {
						known = true
					}
				}
			}
		}
		if group && !known {
			unknown = true
		}
	}
	if unknown {
		runFrontsClient() // the running front's release may serve the word (frontrelease.go)
	}
	on := wayOn(commandWords, asksHelp(words))
	if unknown && len(words) > 0 && (words[0] == "upgrade" || words[0] == "update") && product != "lab" {
		fmt.Fprintf(os.Stderr, "%s: to update Fleet and Fab, run `fleet-upgrade`. Nothing changed.\n", product)
	} else if unknown && product == "fleet" && len(commandWords) > 2 && (commandWords[0] == "config" || commandWords[0] == "setting") && !strings.HasPrefix(commandWords[1], "-") {
		key := ""
		for _, w := range commandWords[2:] {
			if !strings.HasPrefix(w, "-") {
				key = w
				break
			}
		}
		if commandWords[1] == "set" {
			fmt.Fprintf(os.Stderr, "fleet: a setting of the whole service is written with `fleet settings set KEY VALUE --because TEXT`; this project's fabd config with `fab config set`. Nothing changed.\n")
		} else if key != "" {
			fmt.Fprintf(os.Stderr, "fleet: a setting is read with `fleet settings get %s`; one of fab's with `fab config get`. Nothing changed.\n", key)
		} else {
			fmt.Fprintf(os.Stderr, "fleet: a setting is read with `fleet settings get KEY`; one of fab's with `fab config get`. Nothing changed.\n")
		}
	} else if unknown && len(commandWords) > 0 && (commandWords[0] == "room" || commandWords[0] == "post") {
		fmt.Fprintf(os.Stderr, "%s: unknown command %q: a room is read with `fleet chat read --room NAME` and posted in with `fleet chat post --room NAME --stdin`. Nothing changed.\n", product, strings.Join(words, " "))
	} else if unknown && verb == "" && (next == "" || !strings.HasPrefix(next, descriptionListPrefix)) && on != nil {
		// The group's verbs are fab's job verbs, and `submit` is `fab test`'s word; a word the catalog already answers
		// by description keeps that answer (see `on` above).
		fmt.Fprintf(os.Stderr, "%s: unknown command %q: type `%s`. Nothing changed.\n", product, strings.Join(commandWords, " "), strings.Join(on, " "))
	} else if unknown && product == "fab" && len(commandWords) == 1 && groupHelp(table, release, "fleet "+commandWords[0]) != "" {
		fmt.Fprintf(os.Stderr, "%s: unknown command %q: it is a fleet command, so type `fleet %s`. Nothing changed.\n", product, strings.Join(words, " "), strings.Join(words, " "))
	} else if theirs := otherProducts(table, product, commandWords); unknown && theirs != "" {
		fmt.Fprintf(os.Stderr, "%s: unknown command %q: it is a %s command, so type `%s %s`. Nothing changed.\n", product, strings.Join(words, " "), theirs, theirs, theirWords(table, theirs, words))
	} else if unknown {
		fmt.Fprintf(os.Stderr, "%s: unknown command %q (typo or unavailable in this build); %s --help lists its catalog. Nothing changed.\n", product, strings.Join(commandWords, " "), product)
		if call := servedUnderCall(table, product, commandWords); call != "" {
			nearestHint(call)
		} else if read := readNext(table, product, commandWords); read != "" {
			nearestHint(read)
		} else if room := roomTextNext(table, product, commandWords); room != "" {
			nearestHint(room)
		} else {
			nearestHint(next)
		}
	} else {
		text := registeredLine(table, release, product, verb, words)
		if asksHelp(words) {
			// Asked-for help is not an error: this is the answer the copy has, on stdout, exit 0.
			fmt.Print(text)
			os.Exit(0)
		}
		fmt.Fprint(os.Stderr, text)
	}
	os.Exit(3)
}

// otherProducts is "fleet" for a `fab` call whose words only fleet serves, "fab" the other way round, and "" for the rest.
func otherProducts(table *routeTable, product string, words []string) string {
	other := map[string]string{"fleet": "fab", "fab": "fleet"}[product]
	if other == "" {
		return ""
	}
	if verb, route := table.route(other, words); verb == "" || route != routeNew {
		return ""
	}
	return other
}

// readElsewhere is the other program, for a read typed under this one (`fab chat read`): it runs there. Only a verb whose
// last word reads is run; anything that may send, write or delete keeps the refusal that names the program.
func (t *routeTable) readElsewhere(product string, args []string) string {
	if verb, _ := t.route(product, args); verb != "" {
		return ""
	}
	other := otherProducts(t, product, args)
	if other == "" || theirWords(t, other, args) != strings.Join(args, " ") {
		return ""
	}
	verb, _ := t.route(other, args)
	if verb == "fleet chat read" && len(args) > 2 && slices.ContainsFunc(args[2:], func(a string) bool {
		if !strings.HasPrefix(a, "-") || a == "-" {
			return false
		}
		name, _, _ := strings.Cut(strings.TrimLeft(a, "-"), "=")
		return name == "caught-up" || name == "deliver" || name == "output"
	}) {
		return ""
	}
	words := strings.Fields(verb)
	switch words[len(words)-1] {
	case "show", "get", "list", "read", "status", "history", "search", "log", "logs":
		return other
	}
	return ""
}

// theirWords is what to type in the other program: the words as they stand, or the verb's --help where the word after
// it names none of the commands its list holds under that verb (`fab release status` is refused).
func theirWords(table *routeTable, other string, words []string) string {
	verb, _ := table.route(other, words)
	at := len(strings.Fields(verb)) - 1
	if at < len(words) && !strings.HasPrefix(words[at], "-") {
		for registered := range table.Routes {
			if strings.HasPrefix(registered, verb+" ") {
				return strings.TrimPrefix(verb, other+" ") + " --help"
			}
		}
	}
	return strings.Join(words, " ")
}

// helpless is words without their help flags: the group a `--help` was asked of.
func helpless(words []string) []string {
	var out []string
	for _, word := range words {
		if word != "--help" && word != "-h" {
			out = append(out, word)
		}
	}
	return out
}
