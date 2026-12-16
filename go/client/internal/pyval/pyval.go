// Package pyval holds decoded JSON values the way Python's json module and str()/repr() hold and print them, for the
// compiled clients' ports of Python readers whose output must stay byte for byte (fabc's gate reads,
// client/cmd/fabc/gateread.go; the fleet front's land reads, client/cmd/fleet/landread.go). Moved whole from
// gateread.go, where it was written for the gate ledger (12-02), so the second port reads through the same values
// instead of a copy.
package pyval

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"math/big"
	"os"
	"sort"
	"strconv"
	"strings"
	"syscall"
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

// Truth is Python's truthiness of a decoded value.
func Truth(v any) bool {
	switch t := v.(type) {
	case nil:
		return false
	case bool:
		return t
	case string:
		return t != ""
	case Int:
		return t.V.Sign() != 0
	case float64:
		return t != 0
	case []any:
		return len(t) > 0
	case *Obj:
		return t != nil && len(t.Keys) > 0
	}
	return true
}

// IsInt is `type(v) is int`: an integer literal (a bool is not one).
func IsInt(v any) bool {
	_, ok := v.(Int)
	return ok
}

// Number is v as a number for Python's ==: a bool is 0 or 1.
func Number(v any) (*big.Float, bool) {
	switch t := v.(type) {
	case bool:
		if t {
			return big.NewFloat(1), true
		}
		return big.NewFloat(0), true
	case Int:
		return new(big.Float).SetInt(t.V), true
	case float64:
		if math.IsNaN(t) || math.IsInf(t, 0) {
			return nil, false
		}
		return big.NewFloat(t), true
	}
	return nil, false
}

// Equal is Python's == over decoded values.
func Equal(a, b any) bool {
	if x, ok := Number(a); ok {
		y, ok := Number(b)
		return ok && x.Cmp(y) == 0
	}
	switch t := a.(type) {
	case nil:
		return b == nil
	case string:
		s, ok := b.(string)
		return ok && s == t
	case float64: // NaN or an infinity
		f, ok := b.(float64)
		return ok && f == t
	case []any:
		u, ok := b.([]any)
		if !ok || len(u) != len(t) {
			return false
		}
		for i := range t {
			if !Equal(t[i], u[i]) {
				return false
			}
		}
		return true
	case *Obj:
		u, ok := b.(*Obj)
		if !ok || len(u.Keys) != len(t.Keys) {
			return false
		}
		for _, k := range t.Keys {
			if !u.Has(k) || !Equal(t.Vals[k], u.Vals[k]) {
				return false
			}
		}
		return true
	}
	return false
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

// DumpString is ensure_ascii=False's string: the quote, the backslash and the C0 controls escaped, the rest as is.
func DumpString(b *strings.Builder, s string) { dumpString(b, s, false) }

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

// Str is str(v) of a decoded value.
func Str(v any) string {
	switch t := v.(type) {
	case string:
		return t
	case nil:
		return "None"
	case bool:
		if t {
			return "True"
		}
		return "False"
	case Int:
		return t.V.String()
	case float64:
		return ReprFloat(t)
	}
	return Repr(v)
}

// Repr is repr(v) of a decoded value.
func Repr(v any) string {
	switch t := v.(type) {
	case string:
		return ReprString(t)
	case []any:
		parts := make([]string, len(t))
		for i, item := range t {
			parts[i] = Repr(item)
		}
		return "[" + strings.Join(parts, ", ") + "]"
	case *Obj:
		parts := make([]string, len(t.Keys))
		for i, k := range t.Keys {
			parts[i] = ReprString(k) + ": " + Repr(t.Vals[k])
		}
		return "{" + strings.Join(parts, ", ") + "}"
	}
	return Str(v)
}

// printable is str.isprintable for one rune: not Cc, Cf, Cs, Co, Cn, Zl, Zp, nor a Zs other than the space.
func printable(r rune) bool {
	if r == ' ' {
		return true
	}
	return unicode.In(r, unicode.L, unicode.M, unicode.N, unicode.P, unicode.S)
}

func ReprString(s string) string {
	quote := '\''
	if strings.ContainsRune(s, '\'') && !strings.ContainsRune(s, '"') {
		quote = '"'
	}
	var b strings.Builder
	b.WriteRune(quote)
	for _, r := range s {
		switch {
		case r == quote || r == '\\':
			b.WriteByte('\\')
			b.WriteRune(r)
		case r == '\t':
			b.WriteString(`\t`)
		case r == '\n':
			b.WriteString(`\n`)
		case r == '\r':
			b.WriteString(`\r`)
		case r < ' ' || r == 0x7f:
			fmt.Fprintf(&b, `\x%02x`, r)
		case r < 0x7f || printable(r):
			b.WriteRune(r)
		case r <= 0xff:
			fmt.Fprintf(&b, `\x%02x`, r)
		case r <= 0xffff:
			fmt.Fprintf(&b, `\u%04x`, r)
		default:
			fmt.Fprintf(&b, `\U%08x`, r)
		}
	}
	b.WriteRune(quote)
	return b.String()
}

// Space is str.isspace for one rune.
func Space(r rune) bool { return unicode.IsSpace(r) || r >= 0x1c && r <= 0x1f }

// Cut is s[:n] in code points.
func Cut(s string, n int) string {
	if utf8.RuneCountInString(s) <= n {
		return s
	}
	return string([]rune(s)[:n])
}

// Left is "%-Ns" % s.
func Left(s string, n int) string {
	if c := utf8.RuneCountInString(s); c < n {
		return s + strings.Repeat(" ", n-c)
	}
	return s
}

// Splitlines is str.splitlines().
func Splitlines(s string) []string {
	var out []string
	rs := []rune(s)
	start := 0
	for i := 0; i < len(rs); i++ {
		switch rs[i] {
		case '\n', '\v', '\f', 0x1c, 0x1d, 0x1e, 0x85, 0x2028, 0x2029:
			out = append(out, string(rs[start:i]))
			start = i + 1
		case '\r':
			out = append(out, string(rs[start:i]))
			if i+1 < len(rs) && rs[i+1] == '\n' {
				i++
			}
			start = i + 1
		}
	}
	if start < len(rs) {
		out = append(out, string(rs[start:]))
	}
	return out
}

// Join is sep.join(v or ()) over a decoded value; ok is false where Python raises TypeError.
func Join(v any, sep string) (string, bool) {
	if !Truth(v) {
		return "", true
	}
	var words []string
	switch t := v.(type) {
	case []any:
		for _, w := range t {
			s, ok := w.(string)
			if !ok {
				return "", false
			}
			words = append(words, s)
		}
	case string:
		for _, r := range t {
			words = append(words, string(r))
		}
	case *Obj:
		words = t.Keys
	default:
		return "", false
	}
	return strings.Join(words, sep), true
}

// OSError is str(OSError) for an open or read: "[Errno N] Message: 'path'".
func OSError(err error) string {
	var pe *os.PathError
	var errno syscall.Errno
	if errors.As(err, &pe) && errors.As(pe.Err, &errno) {
		msg := errno.Error()
		if msg != "" {
			msg = strings.ToUpper(msg[:1]) + msg[1:]
		}
		return fmt.Sprintf("[Errno %d] %s: %s", int(errno), msg, ReprString(pe.Path))
	}
	return err.Error()
}
