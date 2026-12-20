package main

import (
	"os"
	"path/filepath"
	"syscall"
)

func serveCorpusTick(args []string, call routeCall) routeOutcome {
	argv := corpusTickArgv(call.release, call.verb, args)
	err := syscall.Exec(argv[0], argv, os.Environ())
	routeFail("cannot exec %s, which serves %s: %v", argv[0], call.verb, err)
	return routeOutcome{}
}

// corpusTickArgv is the argv `fleet corpus backup ARGS...` execs: the release's fleetd, `tick corpus`, the verb, then ARGS.
func corpusTickArgv(release, verb string, args []string) []string {
	bin := filepath.Join(release, "bin", "fleetd")
	return append([]string{bin, "tick", "corpus", verb}, args...)
}
