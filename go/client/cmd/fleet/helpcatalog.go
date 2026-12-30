package main

// routes.json remains the command identity/availability catalog. help.json is
// only a build-derived cache of parser pages, not another routing table. A
// single-binary build without the cache still explains its registered domain
// locally, explicitly identifying a summary rather than promising parser flags.
import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"slices"
	"strings"

	"github.com/akapug/fleet/client/internal/commandhelp"
)

type helpPageRow struct {
	Command     string                  `json:"command"`
	Status      string                  `json:"status"`
	Kind        string                  `json:"kind"`
	Page        string                  `json:"page"`
	Raw         commandhelp.Measurement `json:"raw"`
	Rendered    commandhelp.Measurement `json:"rendered"`
	Abbreviated bool                    `json:"abbreviated"`
	HelpOnly    bool                    `json:"help_only,omitempty"`
	FrontOwned  bool                    `json:"front_owned,omitempty"`
}

type cachedHelp struct {
	Schema     int               `json:"schema"`
	Pages      map[string]string `json:"pages"`
	NativeRead []string          `json:"native_read,omitempty"`
	Declined   []string          `json:"declined,omitempty"`
}

func readHelpCache(release string) cachedHelp {
	raw, err := os.ReadFile(filepath.Join(release, "help.json"))
	if err != nil {
		return cachedHelp{}
	}
	var cache cachedHelp
	if json.Unmarshal(raw, &cache) != nil || cache.Schema != 1 {
		return cachedHelp{}
	}
	return cache
}

func readHelpPages(release string) map[string]string {
	return readHelpCache(release).Pages
}

func sourceHelpPage(table *routeTable, release, verb string, pages map[string]string) (string, string) {
	if verb == "fleet help" {
		return productHelp(table, release, "fleet"), "root"
	}
	if verb == "fleet seat rest" {
		return ownerSeatUsage("rest") + "\n", "parser"
	}
	if verb == "fleet chat" {
		return chatUsage + "\n", "parser"
	}
	if page := localUsage(verb); page != "" {
		return page + "\n", "parser"
	}
	if page := pages[verb]; page != "" {
		return page, "parser"
	}
	words := strings.Fields(verb)
	for n := len(words) - 1; n >= 2; n-- {
		prefix := strings.Join(words[:n], " ")
		if page := localUsage(prefix); page != "" {
			return page + "\n", "parser"
		}
		if page := pages[prefix]; page != "" {
			return page, "parser"
		}
	}
	if len(words) == 0 {
		return "", "missing"
	}
	_, domain := table.domainOf(words[0], words[1:])
	page := fmt.Sprintf("usage: %s [args]\n%s: served by this release's resident or bundled handler.\n", verb, verb)
	if domain.Doc != "" {
		page += domain.Doc + "\n"
	}
	page += "Catalog summary only: this single-binary copy lacks the build-derived parser page. Build the client directory for full offline usage.\n"
	return page, "summary"
}

// helpCatalog is machine-readable discovery, deliberately not rendered through
// the human-page budget. Raw and emitted sizes are separate to catch an oversized
// plant even when its rendered page fits. Alias identities remain visible.
func helpCatalog(table *routeTable, release string) []helpPageRow {
	return helpCatalogWithCache(table, release, readHelpCache(release))
}

// The builder starts from compiled owners, never pages from a previous build in
// its output directory. Discovery normally measures the installed cache instead.
func helpCatalogWithCache(table *routeTable, release string, cache cachedHelp) []helpPageRow {
	pages := cache.Pages
	names := map[string]string{}
	helpOnly := map[string]bool{}
	for _, product := range []string{"fleet", "fab", "lab", "land"} {
		for command, status := range catalog(table, release, product) {
			names[command] = status
		}
	}
	for command, status := range names {
		if !strings.HasPrefix(status, "moved") {
			continue
		}
		words := strings.Fields(command)
		for n := 2; n < len(words); n++ {
			prefix := strings.Join(words[:n], " ")
			if _, ok := names[prefix]; !ok {
				names[prefix] = "moved group"
			}
		}
	}
	for command := range pages {
		words := strings.Fields(command)
		if len(words) < 2 {
			continue
		}
		verb, route := table.route(words[0], words[1:])
		if route == routeNew && nativeRoute(release, verb) {
			names[command] = routeStatus(table, release, verb)
		}
	}
	// The bundled read parser also serves bare help for some not-yet routes.
	// Keep their execution status unchanged and label only the help as public.
	// A resident page alone cannot qualify this: provenance comes from fabc's
	// accepted help asks and the same owner selection used by runRouted.
	for _, command := range cache.NativeRead {
		words := strings.Fields(command)
		if len(words) < 2 || pages[command] == "" ||
			!table.nativeReadHelp(words[0], append(slices.Clone(words[1:]), "--help")) ||
			!nativeRoute(release, strings.Join(words[:2], " ")) {
			continue
		}
		if _, ok := names[command]; !ok {
			verb, _ := table.route(words[0], words[1:])
			names[command] = routeStatus(table, release, verb)
		}
		helpOnly[command] = !strings.HasPrefix(names[command], "moved")
	}
	for command := range names {
		words := strings.Fields(command)
		if product, tail, ok := table.aliasOf(release, words[0], words[1:]); ok {
			helpOnly[command] = helpOnly[product+" "+strings.Join(tail, " ")]
		}
	}
	keys := make([]string, 0, len(names))
	for name := range names {
		keys = append(keys, name)
	}
	slices.Sort(keys)
	budget := commandhelp.LocalBudget()
	rows := make([]helpPageRow, 0, len(keys))
	for _, name := range keys {
		words := strings.Fields(name)
		product, tail := words[0], words[1:]
		if to, target, ok := table.aliasOf(release, product, tail); ok {
			product, tail = to, target
		}
		target := product + " " + strings.Join(tail, " ")
		page, kind := sourceHelpPage(table, release, target, pages)
		if names[name] == "moved group" {
			page = groupHelp(table, release, name)
			kind = "group"
		}
		if !strings.HasPrefix(names[name], "moved") && !helpOnly[name] {
			page = name + ": " + names[name] + "\n"
			kind = "unavailable"
		}
		emitted := budget.Render(page)
		if kind == "root" {
			emitted = page // the existing grouped root catalog is not a per-command page
		}
		rows = append(rows, helpPageRow{name, names[name], kind, page, commandhelp.Measure(page), commandhelp.Measure(emitted), page != emitted, helpOnly[name], localUsage(target) != ""})
	}
	return rows
}

// chatHelpVerbs is the chat verbs whose words are no text: a help ask anywhere behind the verb (before --) is help.
// The map value is each verb's flags that take a value: --help as the value of such a flag is a value, not a help ask.
// The lists are the parsers' own valued-flag maps (chatScan's valued, parseChatReadArgs's valued, parseChatReactArgs's
// valueFlags, and the Go flag package's valued flags in runChatPending/runChatWait/runChatJoin/runChatRooms), not a
// third copy. chatHelpEat is the flag that eats the rest of the line as text (ack's --note).
var chatHelpVerbs = map[string]map[string]bool{
	"fleet chat read":    {"--room": true, "--seat": true, "--last": true, "--limit": true, "--since": true, "--after": true, "--recent": true, "--id": true, "--seq": true, "--offset": true, "--artifact": true, "--reviewed-tip": true, "--output": true, "--sock": true, "--key-file": true, "--timeout": true},
	"fleet chat pending": {"--seat": true, "--withdraw": true, "--expire-older": true, "--sock": true, "--key-file": true, "--timeout": true},
	"fleet chat wait":    {"--sock": true, "--key-file": true, "--timeout": true, "--hold-ms": true, "--room": true, "--seat": true, "--waiter": true, "--bundle": true},
	"fleet chat ack":     {"--seat": true, "--sock": true, "--key-file": true, "--timeout": true},
	"fleet chat react":   {"--sock": true, "--key-file": true, "--timeout": true, "--room": true, "--sha": true, "--task": true, "--reply": true, "--seat": true},
	"fleet chat redact":  {"--because": true, "--sock": true, "--key-file": true, "--timeout": true},
	"fleet chat join":    {"--seat": true, "--room": true, "--sock": true, "--key-file": true, "--timeout": true},
	"fleet chat rooms":   {"--sock": true, "--key-file": true, "--timeout": true},
	"fleet chat search":  {"--room": true, "--seat": true, "--since": true, "--until": true, "--count": true, "--limit": true},
	"fleet chat seats":   {},
	"fleet chat roster":  {},
}

// chatHelpEat is the flag whose value is the rest of the line: a help ask after it is text, not help (ack's --note).
var chatHelpEat = map[string]string{"fleet chat ack": "--note"}

// chatHelpAsk is a help ask (--help or -h) in args that is not the value of a valued flag and is before any --.
// The walk mirrors chatScan's own rules: -- ends the options (words after are text), a valued flag's next word is its
// value (so --room --help is a value, not help), and --help=VALUE is a value. The eat flag ends the scan: what follows
// it is text (ack's --note eats the rest of the line).
func chatHelpAsk(args []string, verb string) bool {
	return chatHelpAskWith(args, chatHelpVerbs[verb], chatHelpEat[verb])
}

// chatHelpAskWith is chatHelpAsk over an explicit valued map and eat flag.
func chatHelpAskWith(args []string, valued map[string]bool, eat string) bool {
	for i := 0; i < len(args); i++ {
		word := args[i]
		if word == "--" {
			return false // past --, words are text
		}
		if eat != "" && word == eat {
			return false // the eat flag's value is the rest of the line: a help ask after it is text
		}
		name := word
		if eq := strings.IndexByte(word, '='); eq > 0 {
			name = word[:eq]
		}
		if name == "--help" || name == "-h" {
			if eq := strings.IndexByte(word, '='); eq > 0 {
				continue // --help=VALUE is a value, not a help ask
			}
			if i > 0 && valued[args[i-1]] {
				continue // --help is a valued flag's value, not a help ask
			}
			return true
		}
		if valued[word] && i+1 < len(args) {
			i++ // a valued flag's next word is its value
		}
	}
	return false
}

// A help flag is considered only before --, as in the existing dispatcher. A
// leaf still owns positional data: do not nearest-match arbitrary arguments.
func offlineHelp(table *routeTable, release, product, verb string, args []string) bool {
	if !asksHelp(args) || verb == "fleet help" || table.Routes[verb] != routeNew || !nativeRoute(release, verb) {
		return false
	}
	asked := product + " " + strings.Join(helpless(args), " ")
	pages := readHelpPages(release)
	// Chat verbs whose words are no text: a help ask before -- anywhere behind the verb is help.
	// dm is a help ask only with --read; with text, --help is text.
	if _, ok := chatHelpVerbs[verb]; ok {
		if chatHelpAsk(args, verb) {
			page, _ := sourceHelpPage(table, release, verb, pages)
			fmt.Print(commandhelp.Render(page))
			return true
		}
		return false
	}
	// fleet chat dm and fleet dm: a help ask is help only with --read.
	if verb == "fleet chat dm" || verb == "fleet dm" {
		hasRead := false
		for _, w := range args {
			if w == "--read" {
				hasRead = true
				break
			}
		}
		if hasRead {
			readValued := map[string]bool{"--last": true, "--limit": true, "--since": true, "--after": true, "--recent": true, "--id": true, "--seat": true}
			if chatHelpAskWith(args, readValued, "") {
				page, _ := sourceHelpPage(table, release, verb, pages)
				fmt.Print(commandhelp.Render(page))
				return true
			}
		}
		return false
	}
	// Keep native payload words, option values and literal text with the parser;
	// only an exact grammar-derived subverb may select a cached usage page.
	if localUsage(verb) != "" && len(args)-(len(strings.Fields(verb))-1) != 1 && localUsage(asked) == "" && pages[asked] == "" {
		return false
	}
	// Do not turn a node pin or a leaf's payload into a different help ask.
	if asked != verb && pages[asked] == "" {
		return false
	}
	// Without a generated page or a compiled parser, retain the existing help
	// path for every handler, including resident parsers. A catalog summary is
	// discovery metadata, not a substitute for the owner's actual usage.
	if pages[asked] == "" && pages[verb] == "" {
		_, script := table.Scripts[verb]
		if nativeCompute(verb) || fabVerbs[verb] || script {
			return false
		}
		// A leaf may share its parent's generated parser page. Preserve that
		// real page too; only a metadata-only summary defers to dispatch.
		if _, kind := sourceHelpPage(table, release, verb, pages); kind == "summary" {
			return false
		}
	}
	page := ""
	if pages[asked] != "" {
		page, _ = sourceHelpPage(table, release, asked, pages)
	} else {
		page, _ = sourceHelpPage(table, release, verb, pages)
	}
	fmt.Print(commandhelp.Render(page))
	return true
}
