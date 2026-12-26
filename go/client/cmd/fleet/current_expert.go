package main

import (
	"fmt"
	"os"
	"slices"
)

// serveExpertAsk is `fleet expert ask`. With --wait the service holds the call until the experts have answered, past the
// front's handler deadline, so it is asked for as a land is: again with the one attempt until it answers.
func serveExpertAsk(args []string, call routeCall) routeOutcome {
	keyFile, _, socket, words := splitTransport(args)
	if keyFile != "" || asksHelp(words) || !slices.Contains(words, "--wait") {
		return serveCLI("expert", "ask")(args, call)
	}
	if socket == "" {
		socket = call.socket
	}
	answer, err := landServiceCall(socket, append([]string{"expert", "ask"}, words...))
	if err != nil {
		fmt.Fprintf(os.Stderr, "fleet expert ask: the waited answer did not arrive: %v; an ask that started runs on: `fleet expert ask --status ID` reads it\n", err)
		return routeOutcome{served: true, exit: 1}
	}
	return routeOutcome{served: true, exit: cliFinish(answer)}
}
