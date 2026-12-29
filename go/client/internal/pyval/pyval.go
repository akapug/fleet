// Package pyval holds decoded JSON values the way Python's json module holds and prints them: the mirror's record
// (client/cmd/fabc/mirror.go) must stay byte for byte.
package pyval

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"math/big"
	"sort"
	"strconv"
	"strings"
	"unicode"
	"unicode/utf8"
)

// Obj is a decoded JSON object in Python's dict order: a key's first position, its last value (json.loads).
type Obj struct {
	Keys []string
	Vals map[string]any
}

func NewObj() *Obj { return &Obj{Vals: map[string]any{}} }

func (o *Obj) Get(key string) any {
	if o == nil {
		return nil
	}
	return o.Vals[key]
}

func (o *Obj) Has(key string) bool {
	if o == nil {
		return false
	}
	_, ok := o.Vals[key]
	return ok
}

func (o *Obj) Set(key string, value any) {
	if _, ok := o.Vals[key]; !ok {
		o.Keys = append(o.Keys, key)
	}
	o.Vals[key] = value
}

func (o *Obj) Clone() *Obj {
	out := &Obj{Keys: append([]string(nil), o.Keys...), Vals: make(map[string]any, len(o.Vals))}
	for k, v := range o.Vals {
		out.Vals[k] = v
	}
	return out
}

// Int is a JSON integer literal: Python's arbitrary-precision int.
type Int struct{ V *big.Int }

// Loads is json.loads over one document: integers stay exact, floats are float64, objects keep their order.
func Loads(raw []byte) (any, error) {
	if !utf8.Valid(raw) {
		return nil, errors.New("not utf-8")
	}
	dec := json.NewDecoder(bytes.NewReader(raw))
	dec.UseNumber()
	v, err := decode(dec)
	if err != nil {
		return nil, err
	}
	if _, err := dec.Token(); err != io.EOF {
		return nil, errors.New("extra data")
	}
	return v, nil
}

func decode(dec *json.Decoder) (any, error) {
	tok, err := dec.Token()
	if err != nil {
		return nil, err
	}
	switch t := tok.(type) {
	case json.Delim:
		switch t {
		case '{':
			obj := NewObj()
			for dec.More() {
				ktok, err := dec.Token()
				if err != nil {
					return nil, err
				}
				key, _ := ktok.(string)
				val, err := decode(dec)
				if err != nil {
					return nil, err
				}
				obj.Set(key, val)
			}
			if _, err := dec.Token(); err != nil {
				return nil, err
			}
			return obj, nil
		case '[':
			list := []any{}
			for dec.More() {
				val, err := decode(dec)
				if err != nil {
					return nil, err
				}
				list = append(list, val)
			}
			if _, err := dec.Token(); err != nil {
				return nil, err
			}
			return list, nil
		}
		return nil, errors.New("unexpected delimiter")
	case json.Number:
		lit := t.String()
		if !strings.ContainsAny(lit, ".eE") {
			n, ok := new(big.Int).SetString(lit, 10)
			if !ok {
				return nil, errors.New("bad integer")
			}
			return Int{V: n}, nil
		}
		f, err := strconv.ParseFloat(lit, 64)
		if err != nil && !errors.Is(err, strconv.ErrRange) {
			return nil, err
		}
		return f, nil
	}
	return tok, nil // string, bool, nil
}

// ReprFloat is repr(float): the shortest round-trip digits, in fixed notation for decimal exponents -4 through 15.
func ReprFloat(f float64) string {
	switch {
	case math.IsNaN(f):
		return "nan"
	case math.IsInf(f, 1):
		return "inf"
	case math.IsInf(f, -1):
		return "-inf"
	}
	s := strconv.FormatFloat(f, 'e', -1, 64)
	sign := ""
	if s[0] == '-' {
		sign, s = "-", s[1:]
	}
	mant, expPart, _ := strings.Cut(s, "e")
	exp, _ := strconv.Atoi(expPart)
	digits := strings.Replace(mant, ".", "", 1)
	decpt := exp + 1
	if decpt <= -4 || decpt > 16 {
		out := digits[:1]
		if len(digits) > 1 {
			out += "." + digits[1:]
		}
		esign := "+"
		if exp < 0 {
			esign, exp = "-", -exp
		}
		return fmt.Sprintf("%s%se%s%02d", sign, out, esign, exp)
	}
	switch {
	case decpt <= 0:
		return sign + "0." + strings.Repeat("0", -decpt) + digits
	case decpt >= len(digits):
		return sign + digits + strings.Repeat("0", decpt-len(digits)) + ".0"
	}
	return sign + digits[:decpt] + "." + digits[decpt:]
}

// JSONFloat is json.dumps' float: repr, the non-finite ones by their JavaScript names.
func JSONFloat(f float64) string {
	switch {
	case math.IsNaN(f):
		return "NaN"
	case math.IsInf(f, 1):
		return "Infinity"
	case math.IsInf(f, -1):
		return "-Infinity"
	}
	return ReprFloat(f)
}

// Opts are json.dumps' arguments: Indent is indent= (0 for None), SortKeys sort_keys=True, ASCII ensure_ascii=True, and
// Spaced the default separators (", ", ": ") with no indent; without Spaced and no indent they are (",", ":"). With an
// indent the separators are always (",", ": ").
type Opts struct {
	Indent   int
	SortKeys bool
	ASCII    bool
	Spaced   bool
}

// Dumps is json.dumps(v, ...) under o.
func Dumps(v any, o Opts) string {
	var b strings.Builder
	dumpTo(&b, v, o, 0)
	return b.String()
}

func dumpTo(b *strings.Builder, v any, o Opts, depth int) {
	item, key := ",", ":"
	if o.Indent > 0 {
		key = ": "
	} else if o.Spaced {
		item, key = ", ", ": "
	}
	pad := func(d int) {
		if o.Indent > 0 {
			b.WriteByte('\n')
			b.WriteString(strings.Repeat(" ", d*o.Indent))
		}
	}
	switch t := v.(type) {
	case nil:
		b.WriteString("null")
	case bool:
		if t {
			b.WriteString("true")
		} else {
			b.WriteString("false")
		}
	case string:
		dumpString(b, t, o.ASCII)
	case Int:
		b.WriteString(t.V.String())
	case float64:
		b.WriteString(JSONFloat(t))
	case []any:
		if len(t) == 0 {
			b.WriteString("[]")
			return
		}
		b.WriteByte('[')
		for i, it := range t {
			if i > 0 {
				b.WriteString(item)
			}
			pad(depth + 1)
			dumpTo(b, it, o, depth+1)
		}
		pad(depth)
		b.WriteByte(']')
	case *Obj:
		if len(t.Keys) == 0 {
			b.WriteString("{}")
			return
		}
		keys := t.Keys
		if o.SortKeys {
			keys = append([]string(nil), keys...)
			// sorted() over str keys: code point order, which is UTF-8 byte order.
			sort.Strings(keys)
		}
		b.WriteByte('{')
		for i, k := range keys {
			if i > 0 {
				b.WriteString(item)
			}
			pad(depth + 1)
			dumpString(b, k, o.ASCII)
			b.WriteString(key)
			dumpTo(b, t.Vals[k], o, depth+1)
		}
		pad(depth)
		b.WriteByte('}')
	default:
		dumpString(b, fmt.Sprint(t), o.ASCII)
	}
}

// dumpString is json.dumps' string; ascii is ensure_ascii=True, which escapes every rune outside space..~ as \uXXXX (an
// astral rune as its UTF-16 surrogate pair).
func dumpString(b *strings.Builder, s string, ascii bool) {
	b.WriteByte('"')
	for _, r := range s {
		switch r {
		case '"':
			b.WriteString(`\"`)
		case '\\':
			b.WriteString(`\\`)
		case '\n':
			b.WriteString(`\n`)
		case '\r':
			b.WriteString(`\r`)
		case '\t':
			b.WriteString(`\t`)
		case '\b':
			b.WriteString(`\b`)
		case '\f':
			b.WriteString(`\f`)
		default:
			switch {
			case r < 0x20 || ascii && r >= 0x7f && r <= 0xffff:
				fmt.Fprintf(b, `\u%04x`, r)
			case ascii && r > 0xffff:
				r -= 0x10000
				fmt.Fprintf(b, `\u%04x\u%04x`, 0xd800+(r>>10), 0xdc00+(r&0x3ff))
			default:
				b.WriteRune(r)
			}
		}
	}
	b.WriteByte('"')
}

// Space is str.isspace for one rune.
func Space(r rune) bool { return unicode.IsSpace(r) || r >= 0x1c && r <= 0x1f }
