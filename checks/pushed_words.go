package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
)

// pushedWord is one thing an outgoing commit or annotated tag says of itself. The field is also the path under which a row
// of an allow file admits a name in it.
type pushedWord struct{ object, field, text string }

func (p pushedWord) cure() string {
	switch {
	case strings.HasPrefix(p.field, "tag"):
		return "delete that tag and make it again"
	case strings.HasSuffix(p.field, "message"), p.field == "commit header":
		return "write that commit again with other words"
	}
	return "make that commit again under an identity the project declares (" + identitiesKey + ")"
}

// pushedWords is what the commits of an outgoing log, and the annotated tag that is pushed, say of themselves, read from the
// objects as they leave: git log prints neither a tag nor the header of a merged tag. Who made one is left out where the
// project declares that identity.
func pushedWords(root, log, tip string) ([]pushedWord, error) {
	var ids []string
	for _, line := range strings.Split(log, "\n") {
		if strings.HasPrefix(line, "\x01") {
			ids = append(ids, line[1:])
		}
	}
	var objects [][]byte
	kinds := []string{"commit", "tag"}
	// A tag can tag a tag: one more read for each.
	for tag := tip; tag != ""; {
		read, _, err := readGitBatchObjects(root, []string{tag}, false, kinds...)
		if err != nil {
			return nil, err
		}
		head, _, _ := strings.Cut(string(read[0]), "\n\n")
		next, isTag := strings.CutPrefix(head, "object ")
		if !isTag {
			break
		}
		objects = append(objects, read[0])
		ids = append([]string{tag}, ids...)
		next, kind, _ := strings.Cut(next, "\n")
		if tag = next; !strings.HasPrefix(kind, "type tag\n") {
			break
		}
	}
	commits, _, err := readGitBatchObjects(root, ids[len(objects):], false, kinds...)
	if err != nil {
		return nil, err
	}
	declared := declaredIdentities(root)
	var words []pushedWord
	for i, raw := range append(objects, commits...) {
		tag := i < len(objects)
		say := func(field, text string) { words = append(words, pushedWord{ids[i], field, text}) }
		head, message, _ := strings.Cut(string(raw), "\n\n")
		key := ""
		for _, line := range strings.Split(head, "\n") {
			text, more := strings.CutPrefix(line, " ")
			if !more {
				key, text, _ = strings.Cut(line, " ")
			}
			switch key {
			case "tree", "parent", "object", "type", "gpgsig", "gpgsig-sha256":
			case "author", "committer", "tagger":
				if name, address := splitIdent(text); !declared[identKey(name, address)] {
					who := key
					if tag {
						who = "tag maker"
					}
					say(who+" name", name)
					say(who+" address", address)
				}
			case "tag":
				say("tag name", text)
			default:
				say("commit header", line)
			}
		}
		if tag {
			say("tag message", message)
		} else {
			say("commit message", message)
		}
	}
	return words, nil
}

func splitIdent(ident string) (name, address string) {
	name, address, _ = strings.Cut(ident, "<")
	address, _, _ = strings.Cut(address, ">")
	return strings.TrimSpace(name), strings.TrimSpace(address)
}

func identKey(name, address string) string {
	return strings.ToLower(strings.Join(strings.Fields(name), " ") + " <" + address + ">")
}

func authorIdent(root string) string {
	cmd := newGitCmd(root, "var", "GIT_AUTHOR_IDENT")
	cmd.Env = nil // The author's address may stand in the user's own config, which newGitCmd leaves out.
	ident, _ := cmd.Output()
	return string(ident)
}

// identitiesKey is fab's setting of who may make a project's commits, as the guard's install reads it (commitguard install.rs
// baked): _global under the project's own override (whole list or {add, drop} delta), else who git says the author is.
const identitiesKey = "identity_guard.allowed_identities"

func decodeStringSlice(raw json.RawMessage, nonBlank bool) ([]string, bool) {
	var items []json.RawMessage
	if json.Unmarshal(raw, &items) != nil || items == nil {
		return nil, false
	}
	out := make([]string, len(items))
	for i, item := range items {
		tok := strings.TrimSpace(string(item))
		if len(tok) == 0 || tok[0] != '"' || json.Unmarshal(item, &out[i]) != nil {
			return nil, false
		}
		if nonBlank && strings.TrimSpace(out[i]) == "" {
			return nil, false
		}
	}
	return out, true
}

func applyIdentitiesLayer(base []string, raw json.RawMessage) ([]string, bool) {
	trimmed := strings.TrimSpace(string(raw))
	if strings.HasPrefix(trimmed, "[") {
		return decodeStringSlice(raw, false)
	}
	var delta map[string]json.RawMessage
	if !strings.HasPrefix(trimmed, "{") || json.Unmarshal(raw, &delta) != nil || len(delta) == 0 {
		return nil, false
	}
	for k := range delta {
		if k != "add" && k != "drop" {
			return nil, false
		}
	}
	var add, drop []string
	var ok bool
	if rawAdd, has := delta["add"]; has {
		if add, ok = decodeStringSlice(rawAdd, true); !ok {
			return nil, false
		}
	}
	if rawDrop, has := delta["drop"]; has {
		if drop, ok = decodeStringSlice(rawDrop, true); !ok {
			return nil, false
		}
	}
	dropped, seen := map[string]bool{}, map[string]bool{}
	for _, w := range drop {
		dropped[w] = true
	}
	out := make([]string, 0, len(base)+len(add))
	for _, src := range [][]string{base, add} {
		for _, w := range src {
			if !dropped[w] && !seen[w] {
				seen[w] = true
				out = append(out, w)
			}
		}
	}
	return out, true
}

func declaredIdentities(root string) map[string]bool {
	home := os.Getenv("HOME")
	fab, fleet := os.Getenv("FAB_HOME"), fleetHome()
	if fab == "" {
		if fab = fleet; fab == filepath.Join(home, ".fleet") {
			fab = filepath.Join(home, ".fab")
		}
	}
	layers := []string{"_global"}
	if project := registeredProject(fleet, root); project != "" && project != "_global" {
		layers = append(layers, project)
	}
	var list []string
	for _, layer := range layers {
		var set map[string]json.RawMessage
		raw, err := os.ReadFile(filepath.Join(fab, layer, "settings.json"))
		if err != nil || json.Unmarshal(raw, &set) != nil || set[identitiesKey] == nil {
			continue
		}
		var ok bool
		if list, ok = applyIdentitiesLayer(list, set[identitiesKey]); !ok {
			return nil
		}
	}
	if len(list) == 0 {
		list = []string{authorIdent(root)}
	}
	declared := map[string]bool{}
	for _, who := range list {
		if name, address := splitIdent(who); address != "" {
			declared[identKey(name, address)] = true
		}
	}
	return declared
}

// registeredProject is the project whose folder holds root's git store; a worktree has its project's store.
func registeredProject(fleet, root string) string {
	store, err := git(root, "rev-parse", "--path-format=absolute", "--git-common-dir")
	if err != nil {
		return ""
	}
	store = strings.TrimSpace(store)
	var known struct {
		Projects map[string]struct {
			Path string `json:"path"`
		} `json:"projects"`
	}
	raw, err := os.ReadFile(filepath.Join(fleet, "_global", "registry.json"))
	if err != nil || json.Unmarshal(raw, &known) != nil {
		return ""
	}
	for name, project := range known.Projects {
		if project.Path != "" && (project.Path == store || filepath.Join(project.Path, ".git") == store) {
			return name
		}
	}
	return ""
}
