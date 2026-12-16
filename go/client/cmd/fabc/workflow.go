package main

// Compatibility spellings; authority is the authenticated fabd binding, never
// a checkout path or a URL supplied on argv. The compiled fronts route here.
import (
	"errors"
	"fmt"
	"strconv"
	"strings"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

func workflowRequest(kind string, argv []string) (string, map[string]any, string, error) {
	if len(argv) == 0 {
		return "", nil, "", fmt.Errorf("%s needs a subverb", kind)
	}
	verb, args := argv[0], argv[1:]
	allowed := map[string]map[string]bool{
		"trunk.declare": {"ref": true, "remote": true, "apply": true, "dry-run": true, "base-revision": true, "key": true},
		"pr.open":       {"head": true, "base": true, "tip": true, "title": true, "body": true, "draft": true},
		"pr.reviews":    {"number": true}, "pr.merge": {"number": true, "tip": true},
	}
	op := kind + "." + verb
	own, ok := allowed[op]
	if !ok {
		return "", nil, "", fmt.Errorf("unknown %s subverb %q", kind, verb)
	}
	fields, seen, root := map[string]any{}, map[string]bool{}, ""
	for i := 0; i < len(args); i++ {
		word := args[i]
		if !strings.HasPrefix(word, "--") {
			name := "number"
			if op == "pr.open" {
				name = "head"
			}
			if kind == "trunk" || seen[name] {
				return "", nil, "", fmt.Errorf("unexpected operand %q", word)
			}
			seen[name] = true
			fields[name] = word
			continue
		}
		name := strings.TrimPrefix(word, "--")
		if seen[name] || (!own[name] && name != "client-root" && name != "project" && name != "repo") {
			return "", nil, "", fmt.Errorf("unknown or repeated flag %s", word)
		}
		seen[name] = true
		if name == "apply" || name == "dry-run" || name == "draft" {
			fields[name] = true
			continue
		}
		i++
		if i >= len(args) || strings.HasPrefix(args[i], "--") {
			return "", nil, "", fmt.Errorf("%s needs a value", word)
		}
		if name == "client-root" {
			root = args[i]
		} else {
			fields[strings.ReplaceAll(name, "-", "_")] = args[i]
		}
	}
	if seen["apply"] && seen["dry-run"] {
		return "", nil, "", fmt.Errorf("--apply and --dry-run contradict")
	}
	delete(fields, "dry-run")
	for _, name := range []string{"number", "base_revision"} {
		if value, ok := fields[name]; ok {
			n, err := strconv.Atoi(value.(string))
			if err != nil || n < 0 || (name == "number" && n == 0) {
				return "", nil, "", fmt.Errorf("%s needs a whole number", name)
			}
			fields[name] = n
		}
	}
	return op, fields, root, nil
}

func cmdWorkflow(kind string, argv []string) int {
	op, fields, root, err := workflowRequest(kind, argv)
	if err != nil {
		return die(err.Error())
	}
	binding, err := fabd.Bind(root)
	if err != nil {
		return die(err.Error())
	}
	if _, ok := fields["project"]; !ok {
		fields["project"] = binding.Project
	}
	if _, ok := fields["repo"]; !ok {
		fields["repo"] = binding.Repo
	}
	// A missing registered binding refuses on the server. No path discovery,
	// self-grants, branch publication or credentials are performed by this client.
	// trunk.declare is a read of fabd's own land target: the trunk is declared in the checkout's git config, which
	// fleet's hop writes (fabd/routewrap.py trunk_declare); fabd answers --apply TRUNK_IN_CHECKOUT, naming that store.
	// Forge mutations are not retried after a lost reply: the response is
	// UNKNOWN, never another publication attempt. config.set owns trunk replay.
	reply, err := fabd.Call(binding, proto.Request{Op: op, Fields: fields}, "", 0)
	if err != nil {
		code := classifyJobErr(err)
		if hint := deniedHint(err, op, fields); hint != "" {
			errf("%s", hint)
		}
		return code
	}
	dumpIndent1(reply)
	return 0
}

// deniedHint names, from the caller's own request, why a DENIED that carries no
// detail was given. fabd's denial to a caller with no foothold in the project or
// repo discloses nothing (tests/fabd/test_matrix_f.py), so a bare `REFUSED
// DENIED:` read as a lost grant (11-27, `fab trunk declare --apply`); the client
// says what it sent instead. A denial with a detail already says why: "".
func deniedHint(err error, op string, fields map[string]any) string {
	var ref *fabd.Refused
	if !errors.As(err, &ref) || ref.Code != "DENIED" || strings.TrimSpace(ref.Detail) != "" {
		return ""
	}
	return fmt.Sprintf("fab %s: fabd names no reason, which it does only for a project or repo this principal holds no "+
		"grant in or that is not registered: this call sent project %v, repo %v (`fab whoami` names the principal)",
		strings.ReplaceAll(op, ".", " "), fields["project"], fields["repo"])
}
