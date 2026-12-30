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
	laws          map[string]*Law
	catalog       map[string]json.RawMessage // the catalog's entries, its parts folded in, read once per Reader
	Shipped map[string]*Law
}

type settingsFile struct {
	doc map[string]any
	why string
}

// New is a reader over the catalog under tree (a release or checkout root holding fleetd/fab-defaults.json) and the
// settings files under fabHome.
func New(tree, fabHome string) *Reader {
	return &Reader{tree: tree, fabHome: fabHome, files: map[string]settingsFile{}, laws: map[string]*Law{}}
}

type Law struct {
	Type    string       `json:"type"`
	Scope   string       `json:"scope"`
	Default any          `json:"default"`
	Choices []string     `json:"choices"`
	Min     json.Number  `json:"min"`
	Max     *json.Number `json:"max"`
	EmptyOK bool         `json:"empty_ok"`
	Was     []string     `json:"was"`
}

func (r *Reader) law(key string) (*Law, error) {
	if law, ok := r.laws[key]; ok {
		return law, nil
	}
	path := filepath.Join(r.tree, "fleetd", "fab-defaults.json")
	if r.Shipped != nil && (r.tree == "" || !statExists(path)) {
		if law, ok := r.Shipped[key]; ok {
			r.laws[key] = law
			return law, nil
		}
		return nil, fmt.Errorf("fab setting %s: unknown setting key", key)
	}
	if r.catalog == nil {
		catalog, err := catalogKeys(path)
		if err != nil {
			return nil, err
		}
		r.catalog = catalog
	}
	raw, ok := r.catalog[key]
	if !ok {
		return nil, errors.New(path + " ships no " + key)
	}
	law := &Law{}
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	if err := dec.Decode(law); err != nil {
		return nil, fmt.Errorf("fab setting %s: its catalog entry does not read: %v", key, err)
	}
	r.laws[key] = law
	return law, nil
}

// statExists reports whether path exists as any file type.
func statExists(path string) bool {
	_, err := os.Stat(path)
	return err == nil
}

func (l *Law) valueError(key string, value any) string {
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

func ResolveWordsDelta(base, raw any) ([]any, bool) {
	obj, ok := raw.(map[string]any)
	if !ok || len(obj) == 0 {
		return nil, false
	}
	for k := range obj {
		if k != "add" && k != "drop" {
			return nil, false
		}
	}
	parseList := func(key string) ([]string, bool) {
		v, exists := obj[key]
		if !exists {
			return nil, true
		}
		arr, ok := v.([]any)
		if !ok {
			return nil, false
		}
		out := make([]string, 0, len(arr))
		for _, item := range arr {
			s, ok := item.(string)
			if !ok || strings.TrimSpace(s) == "" {
				return nil, false
			}
			out = append(out, s)
		}
		return out, true
	}
	add, ok := parseList("add")
	if !ok {
		return nil, false
	}
	drop, ok := parseList("drop")
	if !ok {
		return nil, false
	}
	var baseWords []string
	if base != nil {
		arr, ok := base.([]any)
		if !ok {
			return nil, false
		}
		for _, item := range arr {
			s, ok := item.(string)
			if !ok {
				return nil, false
			}
			baseWords = append(baseWords, s)
		}
	}
	out := make([]any, 0, len(baseWords)+len(add))
	seen := make(map[string]struct{}, len(baseWords)+len(add))
	for _, w := range baseWords {
		if slices.Contains(drop, w) {
			continue
		}
		if _, dup := seen[w]; !dup {
			seen[w] = struct{}{}
			out = append(out, w)
		}
	}
	for _, w := range add {
		if slices.Contains(drop, w) {
			continue
		}
		if _, dup := seen[w]; !dup {
			seen[w] = struct{}{}
			out = append(out, w)
		}
	}
	return out, true
}

// pick is settings_products.py _pick for one layer: (value, the layer names it, refusal).
func (r *Reader) pick(key, path string, law *Law, base any) (any, bool, error) {
	got := r.file(path)
	if got.why != "" {
		return nil, false, fmt.Errorf("fab setting %s: %s %s", key, path, got.why)
	}
	doc := got.doc
	if doc == nil {
		return nil, false, nil
	}
	value, named := doc[key]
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
	if law.Type == "words" {
		if merged, ok := ResolveWordsDelta(base, value); ok {
			value = merged
		}
	}
	if bad := law.valueError(key, value); bad != "" {
		return nil, false, fmt.Errorf("fab setting %s: %s refused: %s", key, path, bad)
	}
	return value, true, nil
}

func (r *Reader) Setting(key, project string) (any, error) {
	law, err := r.law(key)
	if err != nil {
		return nil, err
	}
	host, named, err := r.pick(key, filepath.Join(r.fabHome, envhome.Global, "settings.json"), law, law.Default)
	if err != nil {
		return nil, err
	}
	if project != "" && law.Scope == "project" {
		base := law.Default
		if named {
			base = host
		}
		value, own, err := r.pick(key, filepath.Join(r.fabHome, project, "settings.json"), law, base)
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

func CatalogEntry(path, key string) (json.RawMessage, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	entry, found, _, parts, err := scanCatalog(raw, key, false)
	if err != nil {
		return nil, fmt.Errorf("%s: %v", path, err)
	}
	if found {
		return entry, nil
	}
	base := filepath.Dir(path)
	for _, name := range parts {
		files := []string{filepath.Join(base, name)}
		if strings.Contains(name, "*") {
			if files, err = filepath.Glob(filepath.Join(base, name)); err != nil {
				return nil, err
			}
			slices.Sort(files)
		}
		for _, file := range files {
			partRaw, err := os.ReadFile(file)
			if err != nil {
				return nil, err
			}
			partEntry, partFound, _, _, err := scanCatalog(partRaw, key, false)
			if err != nil {
				return nil, fmt.Errorf("%s: %v", file, err)
			}
			if partFound {
				return partEntry, nil
			}
		}
	}
	return nil, errors.New(path + " ships no " + key)
}

// catalogKeys is every raw entry of the settings catalog at path, its parts folded in, the index's own entry
// first: one read of the whole catalog, so a Reader asking several keys parses it once.
func catalogKeys(path string) (map[string]json.RawMessage, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	_, _, indexKeys, parts, err := scanCatalog(raw, "", true)
	if err != nil {
		return nil, fmt.Errorf("%s: %v", path, err)
	}
	if len(parts) == 0 {
		if indexKeys == nil {
			return map[string]json.RawMessage{}, nil
		}
		return indexKeys, nil
	}
	out := map[string]json.RawMessage{}
	base := filepath.Dir(path)
	for _, name := range parts {
		files := []string{filepath.Join(base, name)}
		if strings.Contains(name, "*") {
			if files, err = filepath.Glob(filepath.Join(base, name)); err != nil {
				return nil, err
			}
			slices.Sort(files)
		}
		for _, file := range files {
			partRaw, err := os.ReadFile(file)
			if err != nil {
				return nil, err
			}
			_, _, partKeys, _, err := scanCatalog(partRaw, "", true)
			if err != nil {
				return nil, fmt.Errorf("%s: %v", file, err)
			}
			for key, entry := range partKeys {
				if _, held := out[key]; !held { // the first part that names a key holds it, as the old walk found it
					out[key] = entry
				}
			}
		}
	}
	for key, entry := range indexKeys {
		out[key] = entry
	}
	return out, nil
}

// scanCatalog parses a catalog JSON document in a single zero-reflection pass, validating RFC 8259 syntax while either
// extracting one targetKey (collectAll=false, zero map allocations) or indexing every entry in "keys" (collectAll=true).
func scanCatalog(raw []byte, targetKey string, collectAll bool) (json.RawMessage, bool, map[string]json.RawMessage, []string, error) {
	sc := catalogScanner{b: raw}
	sc.skipWS()
	if sc.pos >= len(sc.b) {
		return nil, false, nil, nil, errors.New("unexpected end of JSON input")
	}
	if sc.b[sc.pos] == 'n' {
		if err := sc.expectLiteral("null"); err != nil {
			return nil, false, nil, nil, err
		}
		sc.skipWS()
		if sc.pos != len(sc.b) {
			return nil, false, nil, nil, fmt.Errorf("invalid character %q after top-level value", sc.b[sc.pos])
		}
		return nil, false, nil, nil, nil
	}
	if sc.b[sc.pos] != '{' {
		return nil, false, nil, nil, fmt.Errorf("cannot unmarshal non-object into catalog document")
	}
	sc.pos++
	sc.skipWS()

	var (
		entry json.RawMessage
		found bool
		all   map[string]json.RawMessage
		parts []string
	)
	if collectAll {
		all = make(map[string]json.RawMessage)
	}

	if sc.pos < len(sc.b) && sc.b[sc.pos] == '}' {
		sc.pos++
	} else {
		for {
			kStart, kEnd, hasEsc, err := sc.readString()
			if err != nil {
				return nil, false, nil, nil, err
			}
			topKey, err := decodeKeyString(sc.b[kStart:kEnd], hasEsc)
			if err != nil {
				return nil, false, nil, nil, err
			}
			sc.skipWS()
			if sc.pos >= len(sc.b) || sc.b[sc.pos] != ':' {
				return nil, false, nil, nil, errors.New("expected ':' after object key")
			}
			sc.pos++
			sc.skipWS()

			switch {
			case strings.EqualFold(topKey, "keys"):
				if sc.pos < len(sc.b) && sc.b[sc.pos] == 'n' {
					if err := sc.expectLiteral("null"); err != nil {
						return nil, false, nil, nil, err
					}
				} else {
					if err := sc.scanKeysObject(targetKey, collectAll, &entry, &found, all); err != nil {
						return nil, false, nil, nil, err
					}
				}
			case strings.EqualFold(topKey, "parts"):
				vStart := sc.pos
				if err := sc.skipValue(0); err != nil {
					return nil, false, nil, nil, err
				}
				vEnd := sc.pos
				var parsed []string
				if err := json.Unmarshal(sc.b[vStart:vEnd], &parsed); err != nil {
					return nil, false, nil, nil, err
				}
				parts = parsed
			default:
				if err := sc.skipValue(0); err != nil {
					return nil, false, nil, nil, err
				}
			}

			sc.skipWS()
			if sc.pos >= len(sc.b) {
				return nil, false, nil, nil, errors.New("unexpected end of JSON input")
			}
			if sc.b[sc.pos] == ',' {
				sc.pos++
				sc.skipWS()
				continue
			}
			if sc.b[sc.pos] == '}' {
				sc.pos++
				break
			}
			return nil, false, nil, nil, fmt.Errorf("invalid character %q after object key:value pair", sc.b[sc.pos])
		}
	}
	sc.skipWS()
	if sc.pos != len(sc.b) {
		return nil, false, nil, nil, fmt.Errorf("invalid character %q after top-level value", sc.b[sc.pos])
	}
	return entry, found, all, parts, nil
}

const catalogMaxDepth = 10000

type catalogScanner struct {
	b   []byte
	pos int
}

func (s *catalogScanner) skipWS() {
	b := s.b
	i := s.pos
	n := len(b)
	for i < n {
		switch b[i] {
		case ' ', '\t', '\r', '\n':
			i++
		default:
			s.pos = i
			return
		}
	}
	s.pos = i
}

func (s *catalogScanner) expectLiteral(lit string) error {
	if s.pos+len(lit) > len(s.b) || string(s.b[s.pos:s.pos+len(lit)]) != lit {
		return fmt.Errorf("invalid literal at offset %d", s.pos)
	}
	s.pos += len(lit)
	return nil
}

func (s *catalogScanner) readString() (start, end int, hasEsc bool, err error) {
	b := s.b
	i := s.pos
	n := len(b)
	if i >= n || b[i] != '"' {
		return 0, 0, false, fmt.Errorf("expected string at offset %d", i)
	}
	start = i
	i++
	for i < n {
		c := b[i]
		if c == '"' {
			s.pos = i + 1
			return start, i + 1, hasEsc, nil
		}
		if c == '\\' {
			hasEsc = true
			i++
			if i >= n {
				return 0, 0, false, errors.New("unexpected end of JSON input in string escape")
			}
			switch b[i] {
			case '"', '\\', '/', 'b', 'f', 'n', 'r', 't':
				i++
			case 'u':
				if i+4 >= n {
					return 0, 0, false, errors.New("unexpected end of JSON input in unicode escape")
				}
				for j := 1; j <= 4; j++ {
					h := b[i+j]
					if !((h >= '0' && h <= '9') || (h >= 'a' && h <= 'f') || (h >= 'A' && h <= 'F')) {
						return 0, 0, false, fmt.Errorf("invalid hex digit %q in unicode escape", h)
					}
				}
				i += 5
			default:
				return 0, 0, false, fmt.Errorf("invalid escape character %q", b[i])
			}
			continue
		}
		if c < 0x20 {
			return 0, 0, false, fmt.Errorf("invalid control character 0x%02x in string", c)
		}
		i++
	}
	return 0, 0, false, errors.New("unexpected end of JSON input in string")
}

func decodeKeyString(quoted []byte, hasEsc bool) (string, error) {
	if !hasEsc {
		return string(quoted[1 : len(quoted)-1]), nil
	}
	var out string
	if err := json.Unmarshal(quoted, &out); err != nil {
		return "", err
	}
	return out, nil
}

func keyMatches(quoted []byte, hasEsc bool, target string) (bool, error) {
	if !hasEsc {
		return string(quoted[1:len(quoted)-1]) == target, nil
	}
	var out string
	if err := json.Unmarshal(quoted, &out); err != nil {
		return false, err
	}
	return out == target, nil
}

func (s *catalogScanner) scanKeysObject(targetKey string, collectAll bool, entry *json.RawMessage, found *bool, all map[string]json.RawMessage) error {
	if s.pos >= len(s.b) || s.b[s.pos] != '{' {
		return fmt.Errorf("cannot unmarshal non-object into catalog keys at offset %d", s.pos)
	}
	s.pos++
	s.skipWS()
	if s.pos < len(s.b) && s.b[s.pos] == '}' {
		s.pos++
		return nil
	}
	for {
		kStart, kEnd, hasEsc, err := s.readString()
		if err != nil {
			return err
		}
		s.skipWS()
		if s.pos >= len(s.b) || s.b[s.pos] != ':' {
			return errors.New("expected ':' after catalog key")
		}
		s.pos++
		s.skipWS()
		vStart := s.pos
		if err := s.skipValue(1); err != nil {
			return err
		}
		vEnd := s.pos

		if collectAll {
			k, err := decodeKeyString(s.b[kStart:kEnd], hasEsc)
			if err != nil {
				return err
			}
			all[k] = json.RawMessage(s.b[vStart:vEnd])
		} else {
			match, err := keyMatches(s.b[kStart:kEnd], hasEsc, targetKey)
			if err != nil {
				return err
			}
			if match {
				*entry = json.RawMessage(s.b[vStart:vEnd])
				*found = true
			}
		}

		s.skipWS()
		if s.pos >= len(s.b) {
			return errors.New("unexpected end of JSON input in keys object")
		}
		if s.b[s.pos] == ',' {
			s.pos++
			s.skipWS()
			continue
		}
		if s.b[s.pos] == '}' {
			s.pos++
			return nil
		}
		return fmt.Errorf("invalid character %q in keys object", s.b[s.pos])
	}
}

func (s *catalogScanner) skipValue(depth int) error {
	if depth > catalogMaxDepth {
		return errors.New("exceeded max JSON nesting depth")
	}
	if s.pos >= len(s.b) {
		return errors.New("unexpected end of JSON input")
	}
	switch s.b[s.pos] {
	case '"':
		_, _, _, err := s.readString()
		return err
	case '{':
		s.pos++
		s.skipWS()
		if s.pos < len(s.b) && s.b[s.pos] == '}' {
			s.pos++
			return nil
		}
		for {
			if _, _, _, err := s.readString(); err != nil {
				return err
			}
			s.skipWS()
			if s.pos >= len(s.b) || s.b[s.pos] != ':' {
				return errors.New("expected ':' in JSON object")
			}
			s.pos++
			s.skipWS()
			if err := s.skipValue(depth + 1); err != nil {
				return err
			}
			s.skipWS()
			if s.pos >= len(s.b) {
				return errors.New("unexpected end of JSON input in object")
			}
			if s.b[s.pos] == ',' {
				s.pos++
				s.skipWS()
				continue
			}
			if s.b[s.pos] == '}' {
				s.pos++
				return nil
			}
			return fmt.Errorf("invalid character %q in JSON object", s.b[s.pos])
		}
	case '[':
		s.pos++
		s.skipWS()
		if s.pos < len(s.b) && s.b[s.pos] == ']' {
			s.pos++
			return nil
		}
		for {
			if err := s.skipValue(depth + 1); err != nil {
				return err
			}
			s.skipWS()
			if s.pos >= len(s.b) {
				return errors.New("unexpected end of JSON input in array")
			}
			if s.b[s.pos] == ',' {
				s.pos++
				s.skipWS()
				continue
			}
			if s.b[s.pos] == ']' {
				s.pos++
				return nil
			}
			return fmt.Errorf("invalid character %q in JSON array", s.b[s.pos])
		}
	case 't':
		return s.expectLiteral("true")
	case 'f':
		return s.expectLiteral("false")
	case 'n':
		return s.expectLiteral("null")
	case '-', '0', '1', '2', '3', '4', '5', '6', '7', '8', '9':
		return s.skipNumber()
	default:
		return fmt.Errorf("invalid character %q looking for beginning of value", s.b[s.pos])
	}
}

func (s *catalogScanner) skipNumber() error {
	b := s.b
	i := s.pos
	n := len(b)
	if i < n && b[i] == '-' {
		i++
	}
	if i >= n {
		return errors.New("unexpected end of JSON input in number")
	}
	if b[i] == '0' {
		i++
	} else if b[i] >= '1' && b[i] <= '9' {
		i++
		for i < n && b[i] >= '0' && b[i] <= '9' {
			i++
		}
	} else {
		return fmt.Errorf("invalid character %q in numeric literal", b[i])
	}
	if i < n && b[i] == '.' {
		i++
		if i >= n || b[i] < '0' || b[i] > '9' {
			return errors.New("expected digit after decimal point in number")
		}
		for i < n && b[i] >= '0' && b[i] <= '9' {
			i++
		}
	}
	if i < n && (b[i] == 'e' || b[i] == 'E') {
		i++
		if i < n && (b[i] == '+' || b[i] == '-') {
			i++
		}
		if i >= n || b[i] < '0' || b[i] > '9' {
			return errors.New("expected digit in number exponent")
		}
		for i < n && b[i] >= '0' && b[i] <= '9' {
			i++
		}
	}
	s.pos = i
	return nil
}
