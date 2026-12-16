package main

import (
	"encoding/json"
	"fmt"
	"sort"
	"strconv"
	"strings"
)

// This file ports Python's json.dumps for the shapes cmd_* print: default
// separators (", ", ": ") when indent is off, the indent=1 layout when on,
// and ensure_ascii string escaping. Go's encoding/json cannot express
// either — its compact form has no spaces and it escapes <, >, & where
// Python does not — so the dumps the Python client prints are rebuilt here.
//
// One known, accepted divergence: Python preserves dict insertion order
// (server reply order for decoded docs, literal order for constructed
// ones). Go maps are unordered, so decoded maps print with sorted keys —
// semantically identical JSON. Constructed outputs use pyOrdered to keep
// client.py's literal key order exactly.

// pyOrdered is an insertion-ordered object for the dict literals client.py
// builds inline (the detach receipt, the config.set reply, identify()).
type pyOrdered [][2]any

// pyJSON renders v the way json.dumps(v) or json.dumps(v, indent=1) does.
// indent <= 0 is the compact default; indent > 0 is the indent=N layout.
func pyJSON(v any, indent int) string {
	var b strings.Builder
	writePyJSON(&b, v, indent, 0)
	return b.String()
}

func writePyJSON(b *strings.Builder, v any, indent, depth int) {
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
		writePyString(b, t)
	case json.Number:
		b.WriteString(t.String())
	case json.RawMessage:
		b.Write(t)
	case int:
		b.WriteString(strconv.Itoa(t))
	case int64:
		b.WriteString(strconv.FormatInt(t, 10))
	case float64:
		b.WriteString(pyFloat(t))
	case []any:
		writePyList(b, t, indent, depth)
	case map[string]any:
		keys := make([]string, 0, len(t))
		for k := range t {
			keys = append(keys, k)
		}
		sort.Strings(keys)
		pairs := make(pyOrdered, 0, len(keys))
		for _, k := range keys {
			pairs = append(pairs, [2]any{k, t[k]})
		}
		writePyOrdered(b, pairs, indent, depth)
	case pyOrdered:
		writePyOrdered(b, t, indent, depth)
	default:
		// A type the port never constructs; emit it readably rather than die.
		writePyString(b, fmt.Sprint(t))
	}
}

func writePyOrdered(b *strings.Builder, pairs pyOrdered, indent, depth int) {
	if len(pairs) == 0 {
		b.WriteString("{}")
		return
	}
	if indent > 0 {
		b.WriteString("{\n")
	} else {
		b.WriteString("{")
	}
	pad := strings.Repeat(" ", (depth+1)*indent)
	closePad := strings.Repeat(" ", depth*indent)
	for i, pair := range pairs {
		if i > 0 {
			b.WriteString(",")
			if indent > 0 {
				b.WriteString("\n")
			} else {
				b.WriteString(" ")
			}
		}
		if indent > 0 {
			b.WriteString(pad)
		}
		key, _ := pair[0].(string)
		writePyString(b, key)
		b.WriteString(": ")
		writePyJSON(b, pair[1], indent, depth+1)
	}
	if indent > 0 {
		b.WriteString("\n")
		b.WriteString(closePad)
	}
	b.WriteString("}")
}

func writePyList(b *strings.Builder, list []any, indent, depth int) {
	if len(list) == 0 {
		b.WriteString("[]")
		return
	}
	if indent > 0 {
		b.WriteString("[\n")
	} else {
		b.WriteString("[")
	}
	pad := strings.Repeat(" ", (depth+1)*indent)
	closePad := strings.Repeat(" ", depth*indent)
	for i, item := range list {
		if i > 0 {
			b.WriteString(",")
			if indent > 0 {
				b.WriteString("\n")
			} else {
				b.WriteString(" ")
			}
		}
		if indent > 0 {
			b.WriteString(pad)
		}
		writePyJSON(b, item, indent, depth+1)
	}
	if indent > 0 {
		b.WriteString("\n")
		b.WriteString(closePad)
	}
	b.WriteString("]")
}

// writePyString is json.dumps' ensure_ascii escaping: quote and backslash
// escaped, the C0 controls their short escapes or \u00XX, and every rune at
// 0x7f or above a \uXXXX (astral runes a UTF-16 surrogate pair) — Python
// does not leave printable non-ASCII raw under ensure_ascii.
func writePyString(b *strings.Builder, s string) {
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
			if r < 0x20 || r >= 0x7f {
				writePyEscape(b, r)
			} else {
				b.WriteRune(r)
			}
		}
	}
	b.WriteByte('"')
}

func writePyEscape(b *strings.Builder, r rune) {
	if r > 0xffff {
		// UTF-16 surrogate pair, as ensure_ascii emits for astral runes.
		r -= 0x10000
		b.WriteString(fmt.Sprintf(`\u%04x\u%04x`, 0xd800+(r>>10), 0xdc00+(r&0x3ff)))
		return
	}
	b.WriteString(fmt.Sprintf(`\u%04x`, r))
}

// pyFloat is repr(float): shortest round-trip with a '.' or exponent always
// present. json.Number fields keep their source literal instead, which is
// what Python's int does for the integral reply fields these verbs print.
func pyFloat(f float64) string {
	s := strconv.FormatFloat(f, 'g', -1, 64)
	if !strings.ContainsAny(s, ".eE") {
		s += ".0"
	}
	return s
}
