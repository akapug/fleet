// Package fabsettings reads one fab setting in the compiled clients the way the fab settings product does
// (fleetd/settings_products.py, through fabd/settingsread.py fab_setting and fabd/routeread.py fab_setting): the
// project's file over the host's (<fab home>/_global/settings.json) over the catalog default (fleetd/fab-defaults.json
// in the release tree), every value held to its catalog law. The front's cold route (client/cmd/fleet/computeroute.go)
// and fab mirror ensure (client/cmd/fabc/mirror.go) both read through it, so a setting has one Go reader.
package fabsettings

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/envhome"
)

// Reader is one pass's settings reads: the release tree's catalog, the fab home's files, each file read once.
type Reader struct {
	tree, fabHome string
	files         map[string]settingsFile
	laws          map[string]*settingLaw
}

type settingsFile struct {
	doc map[string]any
	why string
}

// New is a reader over the catalog under tree (a release or checkout root holding fleetd/fab-defaults.json) and the
// settings files under fabHome.
func New(tree, fabHome string) *Reader {
	return &Reader{tree: tree, fabHome: fabHome, files: map[string]settingsFile{}, laws: map[string]*settingLaw{}}
}

// settingLaw is a fab catalog entry's law (fleetd/settings_catalog.py value_error) for the types these keys use.
type settingLaw struct {
	Type    string       `json:"type"`
	Scope   string       `json:"scope"`
	Default any          `json:"default"`
	Choices []string     `json:"choices"`
	Min     json.Number  `json:"min"`
	Max     *json.Number `json:"max"`
	EmptyOK bool         `json:"empty_ok"`
	Was     []string     `json:"was"`
}

func (r *Reader) law(key string) (*settingLaw, error) {
	if law, ok := r.laws[key]; ok {
		return law, nil
	}
	raw, err := CatalogEntry(filepath.Join(r.tree, "fleetd", "fab-defaults.json"), key)
	if err != nil {
		return nil, err
	}
	law := &settingLaw{}
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	if err := dec.Decode(law); err != nil {
		return nil, fmt.Errorf("fab setting %s: its catalog entry does not read: %v", key, err)
	}
	r.laws[key] = law
	return law, nil
}

// valueError is fleetd/settings_catalog.py value_error for the types a fab route key holds; "" when the law takes it.
func (l *settingLaw) valueError(key string, value any) string {
	switch l.Type {
	case "int", "number":
		n, ok := value.(json.Number)
		if !ok {
			return fmt.Sprintf("%s must be a whole number, not %v", key, value)
		}
		v, err := n.Float64()
		if err != nil || math.IsInf(v, 0) || math.IsNaN(v) {
			return fmt.Sprintf("%s must be a finite number, not %v", key, value)
		}
		if l.Type == "int" && strings.ContainsAny(n.String(), ".eE") {
			return fmt.Sprintf("%s must be a whole number, not %v", key, value)
		}
		if floor, err := l.Min.Float64(); err == nil && v < floor {
			return fmt.Sprintf("%s %v is under its floor of %v", key, value, l.Min)
		}
		if l.Max != nil {
			if ceiling, err := l.Max.Float64(); err == nil && v > ceiling {
				return fmt.Sprintf("%s %v is over its ceiling of %v", key, value, *l.Max)
			}
		}
	case "bool":
		if _, ok := value.(bool); !ok {
			return fmt.Sprintf("%s must be true or false, not %v", key, value)
		}
	case "text":
		text, ok := value.(string)
		if !ok || strings.TrimSpace(text) == "" && !l.EmptyOK {
			return fmt.Sprintf("%s must be non-empty text, not %v", key, value)
		}
	case "choice":
		text, ok := value.(string)
		if !ok || !slices.Contains(l.Choices, text) {
			return fmt.Sprintf("%s must be one of %s, not %v", key, strings.Join(l.Choices, ", "), value)
		}
	case "words":
		words, ok := value.([]any)
		if !ok || len(words) == 0 && !l.EmptyOK {
			return fmt.Sprintf("%s must be a list of words, not %v", key, value)
		}
		for _, word := range words {
			if text, isText := word.(string); !isText || strings.TrimSpace(text) == "" {
				return fmt.Sprintf("%s must be a list of words, not %v", key, value)
			}
		}
	default:
		return fmt.Sprintf("%s names no known settings type (%q)", key, l.Type)
	}
	return ""
}

// file is one override document, read once: absent is no doc and no why.
func (r *Reader) file(path string) settingsFile {
	if got, ok := r.files[path]; ok {
		return got
	}
	var got settingsFile
	raw, err := os.ReadFile(path)
	switch {
	case errors.Is(err, os.ErrNotExist):
	case err != nil:
		got.why = "did not read: " + err.Error()
	default:
		dec := json.NewDecoder(bytes.NewReader(raw))
		dec.UseNumber()
		var doc any
		if err := dec.Decode(&doc); err != nil {
			got.why = "did not read: " + err.Error()
		} else if obj, ok := doc.(map[string]any); !ok {
			got.why = "is not a JSON object"
		} else {
			got.doc = obj
		}
	}
	r.files[path] = got
	return got
}

// pick is settings_products.py _pick for one layer: (value, the layer names it, refusal).
func (r *Reader) pick(key, path string, law *settingLaw) (any, bool, error) {
	got := r.file(path)
	if got.why != "" {
		return nil, false, fmt.Errorf("fab setting %s: %s %s", key, path, got.why)
	}
	doc := got.doc
	if doc == nil {
		return nil, false, nil
	}
	value, named := doc[key]
	// A --until write whose deadline passed reads as the value it replaced (fleetd/settings_until.py view).
	if records, ok := doc["_settings_until"].(map[string]any); ok && named {
		if rec, ok := records[key].(map[string]any); ok && reflect.DeepEqual(rec["value"], value) {
			if until, ok := rec["until"].(json.Number); ok {
				if at, err := until.Float64(); err == nil && at > 0 && !math.IsInf(at, 0) &&
					float64(time.Now().UnixNano())/1e9 >= at {
					if present, _ := rec["prior_present"].(bool); present {
						value = rec["prior"]
					} else {
						named = false
					}
				}
			}
		}
	}
	if !named {
		if _, held := doc[key]; !held {
			for _, old := range law.Was {
				if v, ok := doc[old]; ok {
					value, named = v, true
					break
				}
			}
		}
	}
	if !named {
		return nil, false, nil
	}
	if bad := law.valueError(key, value); bad != "" {
		return nil, false, fmt.Errorf("fab setting %s: %s refused: %s", key, path, bad)
	}
	return value, true, nil
}

// Setting is fabd/routeread.py fab_setting (fabd/settingsread.py fab_setting): the project's file over the host's over the catalog default, a key of project
// scope only reading the project'r. An override that does not read, or that the catalog's law refuses, is an error, never
// the default in its place.
func (r *Reader) Setting(key, project string) (any, error) {
	law, err := r.law(key)
	if err != nil {
		return nil, err
	}
	host, named, err := r.pick(key, filepath.Join(r.fabHome, envhome.Global, "settings.json"), law)
	if err != nil {
		return nil, err
	}
	if project != "" && law.Scope == "project" {
		value, own, err := r.pick(key, filepath.Join(r.fabHome, project, "settings.json"), law)
		if err != nil {
			return nil, err
		}
		if own {
			return value, nil
		}
	}
	if named {
		return host, nil
	}
	return law.Default, nil
}

// CatalogEntry is one key's raw entry in the settings catalog at path, its parts folded in (fleetd/settings_catalog.py
// read_document): an index lists its parts (a name may be a * glob, relative to the index), each part is {"keys": {...}}.
func CatalogEntry(path, key string) (json.RawMessage, error) {
	var index struct {
		Keys  map[string]json.RawMessage `json:"keys"`
		Parts []string                   `json:"parts"`
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	if err := json.Unmarshal(raw, &index); err != nil {
		return nil, fmt.Errorf("%s: %v", path, err)
	}
	if entry, ok := index.Keys[key]; ok {
		return entry, nil
	}
	base := filepath.Dir(path)
	for _, name := range index.Parts {
		files := []string{filepath.Join(base, name)}
		if strings.Contains(name, "*") {
			if files, err = filepath.Glob(filepath.Join(base, name)); err != nil {
				return nil, err
			}
			slices.Sort(files)
		}
		for _, file := range files {
			var part struct {
				Keys map[string]json.RawMessage `json:"keys"`
			}
			raw, err := os.ReadFile(file)
			if err != nil {
				return nil, err
			}
			if err := json.Unmarshal(raw, &part); err != nil {
				return nil, fmt.Errorf("%s: %v", file, err)
			}
			if entry, ok := part.Keys[key]; ok {
				return entry, nil
			}
		}
	}
	return nil, errors.New(path + " ships no " + key)
}
