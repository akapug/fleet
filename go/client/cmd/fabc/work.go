package main

// Peek's native owner needs no fabd or seat credential: Git and measured
// process/pane custody own the room. Work list keeps fleetd's canonical read.
func cmdWork(argv []string) int {
	if len(argv) == 0 || argv[0] != "peek" {
		return cmdRead("work", argv)
	}
	return execPython("workverb.py", argv)
}
