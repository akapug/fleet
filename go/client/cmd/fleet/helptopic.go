package main

// `fleet help [TOPIC...]` (the old verb's spelling: `fleet help VERB` is `fleet VERB --help`), answered from fleet 0.1's
// own catalog: this client's usage table (localUsage, chatUsage), routes.json and its compiled handlers. Help never runs the
// verb it names and never asks the old release: a topic this release does not serve says so.

import (
	"fmt"
	"os"
	"strings"

	"github.com/akapug/fleet/client/internal/commandhelp"
)

// serveHelpTopic is the `fleet help` route's handler. args are the words after `help`; bare `fleet help` and `fleet help
// --all` are answered before routing, as `fleet --help` is (productHelp, productHelpAll).
func serveHelpTopic(args []string, call routeCall) routeOutcome {
	release, err := ownRelease()
	if err != nil {
		routeFail("cannot read which release this is: %v", err)
	}
	table, err := readRoutes(release)
	if err != nil {
		routeFail("%v", err)
	}
	return helpTopic(table, release, args, runRouted)
}

// serveHelpTopicLate is the handler routeHandlers holds: serveHelpTopic reads routeHandlers itself (the catalog asks which
// verbs have a handler, and a served topic reroutes), so routeHandlers reaches it only through a variable bound at init, which
// keeps the two out of one initialization cycle.
func serveHelpTopicLate(args []string, call routeCall) routeOutcome {
	return helpTopicHandler(args, call)
}

var helpTopicHandler func(args []string, call routeCall) routeOutcome

func init() { helpTopicHandler = serveHelpTopic }

// helpTopic answers one topic, in this order: the client's own usage of the verb; the verb's own --help, routed as a bare
// call to it would be, when this release serves it; the verbs this release serves under it; else that the topic is not in
// fleet 0.1 yet (exit 0: asked-for help is no error) or an unknown command (exit 3). route runs `PRODUCT WORDS... --help`.
func helpTopic(table *routeTable, release string, args []string, route func(product string, words []string)) routeOutcome {
	var topic []string
	for _, word := range helpless(args) {
		if strings.HasPrefix(word, "-") {
			// The old verb passed a flag on to the verb it named; help here runs nothing, so a flag has nothing to steer.
			fmt.Fprintf(os.Stderr, "fleet help: unknown flag %q\nusage: fleet help [TOPIC...]    (fleet help --all lists every command with its status)\n", word)
			return routeOutcome{served: true, exit: 2}
		}
		topic = append(topic, word)
	}
	if len(topic) == 0 {
		fmt.Print(productHelp(table, release, "fleet"))
		return routeOutcome{served: true}
	}
	product, words := "fleet", topic
	if to, target, ok := table.aliasOf(release, product, words); ok {
		product, words = to, target
	}
	asked := product + " " + strings.Join(words, " ")
	if asked == "fleet chat" {
		fmt.Print(commandhelp.Render(chatUsage + "\n"))
		return routeOutcome{served: true}
	}
	if usage := localUsage(asked); usage != "" {
		fmt.Print(commandhelp.Render(usage + "\n"))
		return routeOutcome{served: true}
	}
	verb, routed := table.route(product, table.spelledOut(product, words))
	served := func(v string) bool {
		_, script := table.Scripts[v]
		return routed == routeNew && (routeStatus(table, release, v) == "moved" || script)
	}
	if verb == asked && served(verb) {
		route(product, append(append([]string{}, words...), "--help"))
		return routeOutcome{served: true}
	}
	if group := groupHelp(table, release, asked); group != "" {
		fmt.Print(group)
		return routeOutcome{served: true}
	}
	if verb != "" && served(verb) {
		route(product, append(append([]string{}, words...), "--help"))
		return routeOutcome{served: true}
	}
	if page := consolePageTopic(asked); page != "" && verb == "" {
		fmt.Print(commandhelp.Render(page + "\n"))
		return routeOutcome{served: true}
	}
	if next := nearestCommand(table, release, product, words); verb == "" || next != "" {
		fmt.Fprintf(os.Stderr, "fleet help: unknown command %q (a typo, or not in this build); fleet --help lists what fleet 0.1 serves. Nothing changed.\n", asked)
		nearestHint(next)
		return routeOutcome{served: true, exit: 3}
	}
	fmt.Printf("fleet help: %s is not in fleet 0.1 yet: no handler here serves it, so it has no usage to show. %s\n",
		asked, movedNext(table, release, product, verb, asked))
	return routeOutcome{served: true}
}

func consolePageTopic(asked string) string {
	switch asked {
	case "fleet friend", "fleet friends":
		return "friend is not a verb: a friend is let into your console by a press on its Guards page. Sign in with `fleet door`, open Settings > Guards, and under \"People of this Fleet\" open \"Let in a friend who looks in\". Nothing changed."
	default:
		return ""
	}
}
