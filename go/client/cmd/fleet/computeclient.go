package main


import (
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"strings"
)

// computeUnknownExitCode is the exit a routed call's UNKNOWN result ends on.
const computeUnknownExitCode = 90

func computeDirect(release string, line []string, environ []string) (binary string, argv, env []string, refusal string, ok bool) {
	if len(line) == 0 {
		return "", nil, nil, "", false
	}
	found := envLookup(environ)
	lookup := func(name string) string { value, _ := found(name); return value }
	bound := map[string]string{}
	if !computeAsksHelp(line[1:]) {
		root, explicit := lookup("FABD_CLIENT_ROOT"), false
		for i := 1; i < len(line) && line[i] != "--"; i++ {
			if line[i] != "--client-root" {
				continue
			}
			if i+1 >= len(line) || strings.HasPrefix(line[i+1], "--") {
				return "", nil, nil, "fab: --client-root needs a directory; nothing was sent", true
			}
			root, explicit = line[i+1], true
		}
		if explicit {
			bound["FABD_CLIENT_ROOT"] = root
		}
		if root == "" && lookup("FABD_SOCKET") == "" {
			return "", nil, nil, "", false // unbound: the hop resolves its project (or refuses a partial binding by name)
		}
	}
	tree, err := filepath.EvalSymlinks(release)
	if err != nil {
		return "", nil, nil, fmt.Sprintf("fab: this release (%s) does not resolve: %v; nothing was sent", release, err), true
	}
	bound["FABD_DIALECT"] = "runner"
	bound["FABD_EXIT_UNKNOWN"] = strconv.Itoa(computeUnknownExitCode)
	env = make([]string, 0, len(environ)+len(bound))
	for _, kv := range environ {
		if name, _, _ := strings.Cut(kv, "="); bound[name] == "" {
			env = append(env, kv)
		}
	}
	for _, name := range []string{"FABD_CLIENT_ROOT", "FABD_DIALECT", "FABD_EXIT_UNKNOWN"} {
		if value := bound[name]; value != "" {
			env = append(env, name+"="+value)
		}
	}
	one := filepath.Join(tree, fabcBinary)
	if !executable(one) {
		return "", nil, nil, fmt.Sprintf("fab: REFUSED: this release (%s) carries no executable %s; nothing was sent",
			release, fabcBinary), true
	}
	return one, append([]string{one}, line...), env, "", true
}

func computeAsksHelp(words []string) bool {
	return asksHelp(words) || len(words) > 0 && words[0] == "help"
}

// executable reports whether path is a regular file this process may run.
func executable(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.Mode().IsRegular() && info.Mode().Perm()&0o111 != 0
}
