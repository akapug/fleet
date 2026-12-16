package main

import (
	"fmt"
	"os"
	"strings"

	"github.com/akapug/fleet-gen5/go/fabclient"
)

func isHelpWord(w string) bool {
	return w == "-h" || w == "--help" || w == "help"
}

// runRouted resolves unbound fab calls through gen5's front routing (fabclient.ResolveCall)
// before dispatching to run(), so standalone fabclient serves unbound test/build/run/nodes/
// capacity/whoami/job/host-first invocations without needing a separate Python routewrap hop.
func runRouted(args []string) int {
	if len(args) > 0 && (args[0] == "mirror" || isHelpWord(args[0])) {
		return run(args)
	}
	d := fabclient.ResolveCall(args, fabclient.RouteOptions{DeferSubmitOnboard: true})
	if d.ExitCode != 0 {
		if d.Refusal != "" {
			fmt.Fprintln(os.Stderr, d.Refusal)
		}
		return d.ExitCode
	}
	type savedEnv struct {
		key string
		val string
		had bool
	}
	var restore []savedEnv
	for k, v := range d.Env {
		if v == "" {
			continue
		}
		prev, had := os.LookupEnv(k)
		restore = append(restore, savedEnv{key: k, val: prev, had: had})
		_ = os.Setenv(k, v)
	}
	defer func() {
		for _, s := range restore {
			if s.had {
				_ = os.Setenv(s.key, s.val)
			} else {
				_ = os.Unsetenv(s.key)
			}
		}
	}()
	line := normalizeRoutedLine(d.Line)
	if d.Onboard != nil {
		return cmdTestRouted(line[1:], d.Onboard)
	}
	return run(line)
}

func normalizeRoutedLine(line []string) []string {
	if len(line) == 0 {
		return line
	}
	switch line[0] {
	case "build":
		return injectDefaultKind(line[1:], "CARGO_BUILD")
	case "run":
		return injectDefaultKind(line[1:], "BUILD")
	default:
		return line
	}
}

func testFlagTakesValue(flag string) bool {
	switch flag {
	case "--client-root", "--repo", "--ref", "--tree", "--project", "--repo-id", "--fabd-repo",
		"--kind", "--suite", "--cores", "--cores-max", "--cores-exact", "--exact", "--slots", "--memory-gb", "--scratch-gb", "--wall-min",
		"--input", "--artifact", "--hub-port", "--require", "--serves", "--host", "--role", "--strict",
		"--executor", "--isolated-network", "--isolated-toolchain", "--supersede-key", "--key",
		"--priority", "--min-core-speed", "--compiler-use",
		"--again", "--steps", "--only", "--job-id", "--control", "--rerun-since", "--state":
		return true
	}
	return false
}

func injectDefaultKind(rest []string, kind string) []string {
	var laneChoosesKind, suiteNamed, hasCommand bool
	for i := 0; i < len(rest); i++ {
		w := rest[i]
		if w == "--" {
			hasCommand = i+1 < len(rest)
			break
		}
		if !strings.HasPrefix(w, "-") {
			hasCommand = true
			break
		}
		flag, _, hasEq := strings.Cut(w, "=")
		switch flag {
		case "--kind":
			return append([]string{"test"}, rest...)
		case "--again", "--steps":
			laneChoosesKind = true
		case "--suite":
			suiteNamed = true
		}
		if !hasEq && testFlagTakesValue(flag) {
			i++
		}
	}
	// The BUILD default of `fab run` is not an override of a recorded kind, step plan, or bare suite.
	if kind == "BUILD" && (laneChoosesKind || suiteNamed && !hasCommand) {
		return append([]string{"test"}, rest...)
	}
	out := make([]string, 0, len(rest)+3)
	out = append(out, "test", "--kind", kind)
	out = append(out, rest...)
	return out
}
