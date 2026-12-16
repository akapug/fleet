package main

// fab gate list and fab gate show, served here: the gate receipt ledger's two readers, ported from fabd/gate.py
// (cmd_list, cmd_show, print_row, evidence, standing) and fabd/gateread.py (find, receipt_rows, newest,
// _lines_backward, _restore) with fabd/gatereceipt.py's receipt_id, so a read of the ledger runs no Python
// (the Rust-sole switch's removal witness counted both, 12-02). The output is the Python reader's, byte for byte:
// tests/fabd/test_gate_read_native.py holds every shape against the Python functions on one ledger. Bare fab gate
// (run, join, import, reconcile, audits) is still fabd/gate.py, the receipt writer.

import (
	"bufio"
	"bytes"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"math"
	"math/big"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"unicode/utf8"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/pyval"
)

// gatePage is fabd/gate.py's usage block (its docstring's second paragraph), what `fab gate list|show --help` prints.
const gatePage = "    fab gate [run] [--repo DIR] [--serial] [--json] [--label L] [--host NODE] [--cores N|MIN:MAX] [--min-core-speed D]\n" +
	"                                          [--p0|--research|--priority C] [--strict WHY]\n" +
	"                                          [--no-supersede]  keep an older queued run of this branch's gate (default: a newer\n" +
	"                                          `fab gate` on the same branch cancels it; fabd queue.supersede_queued)\n" +
	"                                          MIN:MAX is a floor: the job queues until a node has MIN free (the gate's timeouts\n" +
	"                                          need it); without --cores the declaration's `gate.cores` is the ask. --min-core-speed\n" +
	"                                          (or `gate.min_core_speed`) is a capability: a pin never falls back below it\n" +
	"    fab gate run --plan [--json]          the declared command this tree would run, answered here; nothing runs\n" +
	"    fab gate run --detach [--json]        submit and return its canonical job id; `--join JOB` (or reconcile) later fetches\n" +
	"                                          its artifacts and imports the receipt, and a red job's log names its failing legs\n" +
	"    fab gate show ID [--json]             one receipt, its id recomputed from its content\n" +
	"    fab gate list [--limit N] [--json]    the newest receipts\n" +
	"    fab gate --join JOB [--repo DIR]      follow a gate job this host dispatched, then import its receipt\n" +
	"    fab gate --join-shards NONCE          follow a sharded gate a lost client handed off, then import its union receipt\n" +
	"    fab gate --import JOB [--repo DIR]    import a finished gate job's receipt\n" +
	"    fab gate import PATH [--repo DIR]     import a fetched gate-receipts.jsonl\n" +
	"    fab gate reconcile [--json]           import every finished gate job whose client died before it could (a client\n" +
	"                                          signalled away hands its job to a detached `--join` itself; this is for a SIGKILL)\n"

// gateHelp answers fabd/gate.py main's help asks: a list/show child asking help before any --, with gate.py's page.
// Any other help ask is fabc's own gate usage.
func gateHelp(args []string) (string, bool) {
	if len(args) > 0 && (args[0] == "list" || args[0] == "show") {
		for _, word := range args[1:] {
			if word == "--" {
				return "", false
			}
			if word == "--help" || word == "-h" {
				return gatePage, true
			}
		}
		return "", false
	}
	return gateUsage, asksHelp(args)
}

// The receipt ledger's names (fabd/gatereceipt.py RECEIPTS, TEXT_CAP, PROTOCOL_EXIT; fabd/gateread.py ID, BLOCK).
const (
	gateLedger       = "gate-receipts.jsonl"
	gateTextCap      = 500
	gateProtocolExit = "exit"
	gateBlock        = 1 << 20
)

var gateReceiptID = regexp.MustCompile(`^[0-9a-f]{4,16}$`)

// gateText is gatereceipt.text: str(value or "") with its whitespace collapsed, cut at TEXT_CAP with the cut visible.
func gateText(v any) string {
	s := ""
	if pyval.Truth(v) {
		s = pyval.Str(v)
	}
	line := strings.Join(strings.FieldsFunc(s, pyval.Space), " ")
	if utf8.RuneCountInString(line) <= gateTextCap {
		return line
	}
	return pyval.Cut(line, gateTextCap-3) + "..."
}

// ------------------------------------------------------------------------------------------- receipt identity

// gateFields and gateExcludes are gatereceipt.FIELDS and EXCLUDES: which receipt version binds what.
var gateFields = map[string]int64{"post_run_bracket": 2, "failure_identities": 2, "base_check": 3, "host": 4,
	"failure_record": 8, "sharded_authority": 9}

const (
	gateCachedV  = 5
	gateFocusedV = 6
	gateSliceV   = 10
	gateAuditV   = 11
	gateUnionV   = 12
	gateShardV   = 13
)

var gateExcludes = map[int64][]string{gateSliceV: {"sharded_authority"}, gateAuditV: {"sharded_authority"},
	gateUnionV: {"sharded_authority"}, gateShardV: {"sharded_authority"}}

// gateHas is gatereceipt._has.
func gateHas(row *pyval.Obj, field string) bool {
	v, ok := row.Get("v").(pyval.Int)
	since, known := gateFields[field]
	if !ok || !known || v.V.Cmp(big.NewInt(since)) < 0 {
		return false
	}
	if v.V.IsInt64() {
		for _, f := range gateExcludes[v.V.Int64()] {
			if f == field {
				return false
			}
		}
	}
	return true
}

func gateVIs(row *pyval.Obj, n int64) bool {
	v, ok := row.Get("v").(pyval.Int)
	return ok && v.V.IsInt64() && v.V.Int64() == n
}

// gateIdentity is gateread._identity over gatereceipt.receipt_id: the row's 16-hex content id, or "" where Python
// answers None (a grammar it cannot judge, or a field that raised).
func gateIdentity(row *pyval.Obj) string {
	if row == nil || !pyval.IsInt(row.Get("v")) || gateVIs(row, gateCachedV) {
		return ""
	}
	ident, _ := row.Get("interpreter").(*pyval.Obj)
	parts := []any{row.Get("ts"), row.Get("head"), row.Get("tree"), row.Get("dirty")}
	some := row.Has("head_after") || row.Has("tree_after") || row.Has("dirty_after")
	all := row.Has("head_after") && row.Has("tree_after") && row.Has("dirty_after")
	bracket := gateHas(row, "post_run_bracket")
	if !bracket && some && !all {
		return ""
	}
	if bracket || all {
		parts = append(parts, row.Get("head_after"), row.Get("tree_after"), row.Get("dirty_after"))
	}
	parts = append(parts, ident.Get("name"), ident.Get("language"), ident.Get("executable"))
	argv := row.Get("argv")
	joined, ok := pyval.Join(argv, " ")
	if !ok {
		return ""
	}
	parts = append(parts, joined, row.Get("status"), row.Get("ran"), row.Get("skipped"))
	if bracket || all {
		parts = append(parts, row.Get("rc"))
	}
	parts = append(parts, row.Get("repo_id"))
	dump := func(v any) string { return pyval.Dumps(v, pyval.Opts{SortKeys: true}) }
	if gateHas(row, "failure_identities") {
		parts = append(parts, "failure-identities-v2", dump(row.Get("failures")), row.Get("failures_unreadable"))
	}
	if gateHas(row, "base_check") {
		parts = append(parts, "base-check-v3", dump(row.Get("base_check")))
	}
	if gateHas(row, "host") {
		host, _ := row.Get("host").(*pyval.Obj)
		parts = append(parts, "host-v4", host.Get("node"), host.Get("system"), host.Get("release"), host.Get("id"))
	}
	if gateVIs(row, gateFocusedV) {
		parts = append(parts, "focus-v6", row.Get("suite"), dump(row.Get("focus")))
	}
	if row.Get("suite_command") != nil {
		parts = append(parts, "suite-command-v1", row.Get("suite"), dump(row.Get("suite_command")))
	}
	for _, kt := range [][2]string{{"containment", "containment-v1"}, {"module_data", "module-data-v1"},
		{"load_outcomes", "load-outcomes-v1"}, {"source_census", "source-census-v1"}, {"unrun", "unrun-v1"}} {
		if row.Has(kt[0]) {
			parts = append(parts, kt[1], dump(row.Get(kt[0])))
		}
	}
	if row.Get("land_scope") != nil {
		parts = append(parts, "land-scope-v1", row.Get("suite"), dump(row.Get("land_scope")))
	}
	if row.Get("quarantine") != nil {
		parts = append(parts, "quarantine-v1", dump(row.Get("quarantine")))
	}
	if gateHas(row, "failure_record") {
		parts = append(parts, "failure-record-v8", row.Get("failure_total"), row.Get("failure_diagnostics_omitted"),
			dump(row.Get("failure_chunks")))
	}
	structured := false
	for _, blk := range []struct {
		test       bool
		tag, block string
	}{
		{gateHas(row, "sharded_authority"), "sharded-authority-v9", "sharded_authority"},
		{gateVIs(row, gateSliceV), "slice-authority-v10", "slice_authority"},
		{gateVIs(row, gateAuditV), "project-audit-v11", "project_audit"},
		{gateVIs(row, gateUnionV), "gate-union-v12", "union"},
		{gateVIs(row, gateShardV), "gate-shard-v13", "shard"},
	} {
		if !blk.test {
			continue
		}
		key := "authority"
		if blk.block == "project_audit" {
			key = "audit"
		}
		doc := pyval.NewObj()
		doc.Set("argv", argv)
		doc.Set("interpreter", row.Get("interpreter"))
		doc.Set(key, row.Get(blk.block))
		parts = append(parts, blk.tag, row.Get("suite"), dump(doc))
		structured = true
	}
	var payload string
	if structured {
		payload = pyval.Dumps(parts, pyval.Opts{})
	} else {
		words := make([]string, len(parts))
		for i, p := range parts {
			words[i] = pyval.Str(p)
		}
		payload = strings.Join(words, "\x00")
	}
	sum := sha256.Sum256([]byte(payload))
	return hex.EncodeToString(sum[:])[:16]
}

// ------------------------------------------------------------------------------------------- the ledger, read backward

// gateLedgerPath is gateread.ledger_path: <fab home>/_global/gate-receipts.jsonl.
func gateLedgerPath() (string, error) {
	home, err := envhome.FabHome()
	if err != nil {
		return "", err
	}
	return filepath.Join(home, "_global", gateLedger), nil
}

// asciiStrip is bytes.strip(): ASCII whitespace only.
func asciiStrip(b []byte) []byte { return bytes.Trim(b, " \t\n\r\x0b\x0c") }

// gateLinesBackward is gateread._lines_backward: each complete line from the end, newest first, read in blocks; a final
// line with no newline is no completed event. yield answers whether to go on.
func gateLinesBackward(path string, yield func([]byte) bool) error {
	fh, err := os.Open(path)
	if err != nil {
		return err
	}
	defer fh.Close()
	end, err := fh.Seek(0, io.SeekEnd)
	if err != nil {
		return err
	}
	var rest []byte
	tail := true
	for end > 0 {
		start := max(end-gateBlock, 0)
		chunk := make([]byte, end-start, end-start+int64(len(rest)))
		if _, err := fh.ReadAt(chunk, start); err != nil && err != io.EOF {
			return err
		}
		chunk = append(chunk, rest...)
		end = start
		lines := bytes.Split(chunk, []byte("\n"))
		if tail {
			lines = lines[:len(lines)-1]
			tail = !bytes.Contains(chunk, []byte("\n"))
		}
		rest = nil
		if start > 0 && len(lines) > 0 {
			rest, lines = lines[0], lines[1:]
		}
		for i := len(lines) - 1; i >= 0; i-- {
			if len(asciiStrip(lines[i])) > 0 && !yield(lines[i]) {
				return nil
			}
		}
	}
	if len(asciiStrip(rest)) > 0 {
		yield(rest)
	}
	return nil
}

// gateRestore is gateread._restore: the hash-, length- and id-bound logical row, nil when it does not bind, an error
// where Python raises.
func gateRestore(reference *pyval.Obj, fragments map[string]*pyval.Obj, gateOnly bool) (*pyval.Obj, error) {
	var raw []byte
	refs, _ := reference.Get("fragments").([]any)
	for _, r := range refs {
		name, _ := r.(string)
		part, ok := fragments[name]
		if !ok {
			return nil, nil
		}
		data, ok := part.Get("data").(string)
		if !ok {
			return nil, errors.New("fragment data is not text")
		}
		if strings.ContainsAny(data, "\r\n") { // b64decode(validate=True) refuses what Go's decoder skips
			return nil, errors.New("non-base64 digit found")
		}
		decoded, err := base64.StdEncoding.DecodeString(data)
		if err != nil {
			return nil, err
		}
		raw = append(raw, decoded...)
	}
	if !pyval.Equal(pyval.Int{V: big.NewInt(int64(len(raw)))}, reference.Get("bytes")) {
		return nil, nil
	}
	sum := sha256.Sum256(raw)
	if want, ok := reference.Get("sha256").(string); !ok || want != hex.EncodeToString(sum[:]) {
		return nil, nil
	}
	doc, err := pyval.Loads(raw)
	if err != nil {
		return nil, err
	}
	row, ok := doc.(*pyval.Obj)
	if !ok || !pyval.Equal(row.Get("id"), reference.Get("id")) {
		return nil, nil
	}
	event := row.Get("event")
	if event == "gate" {
		return row, nil
	}
	if s, ok := event.(string); !gateOnly && ok && s != "" {
		return row, nil
	}
	return nil, nil
}

func allStrings(list []any) bool {
	for _, v := range list {
		if _, ok := v.(string); !ok {
			return false
		}
	}
	return true
}

// gateFind is gateread.find (not strict): the newest receipt whose id is want, or the one row a shorter prefix names.
func gateFind(want, path string) (*pyval.Obj, string) {
	want = strings.ToLower(strings.TrimFunc(want, pyval.Space))
	if !gateReceiptID.MatchString(want) {
		return nil, "not a receipt id: " + pyval.ReprString(want)
	}
	key := []byte(`"id":"` + want)
	hits, unverifiable := map[string]*pyval.Obj{}, false
	var order, pendingOrder []string
	pending, fragments := map[string]*pyval.Obj{}, map[string]*pyval.Obj{}
	hit := func(rid string, row *pyval.Obj) {
		if _, seen := hits[rid]; !seen {
			hits[rid] = row
			order = append(order, rid)
		}
	}
	done := func() bool {
		_, found := hits[want]
		return len(want) == 16 && found
	}
	err := gateLinesBackward(path, func(line []byte) bool {
		if len(pending) > 0 && bytes.Contains(line[:min(len(line), 80)], []byte(`"gate-receipt-fragment"`)) {
			doc, err := pyval.Loads(line)
			if err != nil {
				return true
			}
			frag, ok := doc.(*pyval.Obj)
			if !ok {
				return true
			}
			id, ok := frag.Get("id").(string)
			if !ok {
				return true
			}
			fragments[id] = frag
			for _, rid := range append([]string(nil), pendingOrder...) {
				ref, live := pending[rid]
				if !live {
					continue
				}
				complete := true
				refs, _ := ref.Get("fragments").([]any)
				for _, f := range refs {
					if _, ok := fragments[f.(string)]; !ok {
						complete = false
						break
					}
				}
				if !complete {
					continue
				}
				row, err := gateRestore(ref, fragments, true)
				if err != nil {
					return true // Python's except: this fragment's pass ends here, the reference still pending
				}
				delete(pending, rid)
				if row != nil && gateIdentity(row) == rid {
					hit(rid, row)
				}
			}
			return !done()
		}
		if !bytes.Contains(line, key) {
			return true
		}
		doc, err := pyval.Loads(line)
		if err != nil {
			return true
		}
		row, ok := doc.(*pyval.Obj)
		if !ok {
			return true
		}
		rid := ""
		if id := row.Get("id"); pyval.Truth(id) {
			rid = pyval.Str(id)
		}
		if !strings.HasPrefix(rid, want) {
			return true
		}
		switch row.Get("event") {
		case "gate-receipt-reference":
			if refs, ok := row.Get("fragments").([]any); ok && len(refs) > 0 && allStrings(refs) {
				if _, seen := pending[rid]; !seen {
					pending[rid] = row
					pendingOrder = append(pendingOrder, rid)
				}
			}
		case "gate":
			if gateIdentity(row) == rid {
				hit(rid, row)
			} else {
				unverifiable = true
			}
		}
		return !done()
	})
	switch {
	case errors.Is(err, os.ErrNotExist):
		return nil, fmt.Sprintf("no minted gate receipt %s: the ledger %s does not exist", want, path)
	case err != nil:
		return nil, "receipt ledger unavailable: " + pyval.OSError(err)
	case len(hits) > 1:
		return nil, fmt.Sprintf("%s matches %d receipts; use more characters", want, len(hits))
	case len(hits) == 1:
		return hits[order[0]], ""
	case unverifiable:
		return nil, want + " is in the ledger but its id does not recompute from its content (a cached v5 receipt, or a row " +
			"changed after it was written), so it binds nothing"
	}
	return nil, "no minted gate receipt " + want + "; run `fab gate`"
}

// gateSlot is one logical row of gateread.receipt_rows in append order: a plain gate row, or a reference waiting on
// its fragments.
type gateSlot struct {
	done      bool
	row       *pyval.Obj
	reference *pyval.Obj
	rid       string
	supported bool
	missing   map[string]bool
	fragments map[string]*pyval.Obj
}

// gateReceiptRows is gateread.receipt_rows (not strict): logical gate rows, newest first, a reference ordered by its
// own append position.
func gateReceiptRows(path string, yield func(*pyval.Obj) bool) error {
	var ordered []*gateSlot
	waiting := map[string][]*gateSlot{}
	stop := false
	emit := func(slot *gateSlot) {
		if !stop && slot.row != nil && slot.row.Get("event") == "gate" && !yield(slot.row) {
			stop = true
		}
	}
	err := gateLinesBackward(path, func(line []byte) bool {
		doc, err := pyval.Loads(line)
		if err != nil {
			return true
		}
		row, ok := doc.(*pyval.Obj)
		if !ok {
			return true
		}
		switch row.Get("event") {
		case "gate-receipt-reference":
			rid, isStr := row.Get("id").(string)
			refs, ok := row.Get("fragments").([]any)
			if !ok || len(refs) == 0 || !allStrings(refs) {
				ordered = append(ordered, &gateSlot{done: true})
				break
			}
			slot := &gateSlot{reference: row, rid: rid, supported: isStr && gateReceiptID.MatchString(rid),
				missing: map[string]bool{}, fragments: map[string]*pyval.Obj{}}
			for _, r := range refs {
				slot.missing[r.(string)] = true
			}
			ordered = append(ordered, slot)
			for r := range slot.missing {
				waiting[r] = append(waiting[r], slot)
			}
		case "gate-receipt-fragment":
			id, ok := row.Get("id").(string)
			if !ok {
				break
			}
			slots := waiting[id]
			delete(waiting, id)
			for _, slot := range slots {
				slot.fragments[id] = row
				delete(slot.missing, id)
				if len(slot.missing) > 0 {
					continue
				}
				restored, err := gateRestore(slot.reference, slot.fragments, slot.supported)
				if err != nil || restored != nil && slot.supported && gateIdentity(restored) != slot.rid {
					restored = nil
				}
				*slot = gateSlot{done: true, row: restored}
			}
		case "gate":
			ordered = append(ordered, &gateSlot{done: true, row: row})
		}
		for len(ordered) > 0 && ordered[0].done && !stop {
			emit(ordered[0])
			ordered = ordered[1:]
		}
		return !stop
	})
	if err != nil {
		return err
	}
	for _, slot := range ordered {
		if slot.done {
			emit(slot)
		}
	}
	return nil
}

// gateNewest is gateread.newest: the newest limit receipts whose ids recompute, oldest first.
func gateNewest(limit int, path string) []*pyval.Obj {
	rows := []*pyval.Obj{}
	if limit <= 0 {
		return rows
	}
	_ = gateReceiptRows(path, func(row *pyval.Obj) bool {
		var mine any // _identity's None
		if ident := gateIdentity(row); ident != "" {
			mine = ident
		}
		if pyval.Equal(mine, row.Get("id")) {
			rows = append(rows, row)
		}
		return len(rows) < limit
	})
	for i, j := 0, len(rows)-1; i < j; i, j = i+1, j-1 {
		rows[i], rows[j] = rows[j], rows[i]
	}
	return rows
}

// ------------------------------------------------------------------------------------------- the two verbs

// gateInterp is the "CPython-3.14.7" word evidence and print_row share.
func gateInterp(row *pyval.Obj) string {
	ident, _ := row.Get("interpreter").(*pyval.Obj)
	name := ident.Get("name")
	if !pyval.Truth(name) {
		return "UNKNOWN"
	}
	shown := pyval.Str(name)
	if name == "cpython" {
		shown = "CPython"
	}
	lang := ident.Get("language")
	if !pyval.Truth(lang) {
		lang = "?"
	}
	return shown + "-" + pyval.Str(lang)
}

// pyOr is str(v or fallback).
func pyOr(v any, fallback string) string {
	if pyval.Truth(v) {
		return pyval.Str(v)
	}
	return fallback
}

// gateEvidence is fabd/gate.py evidence: the binding token first, the rest for a human.
func gateEvidence(row *pyval.Obj) string {
	host, _ := row.Get("host").(*pyval.Obj)
	declared, _ := row.Get("suite_command").(*pyval.Obj)
	var counts string
	if declared.Get("protocol") == gateProtocolExit {
		rc := "?"
		if pyval.IsInt(row.Get("rc")) {
			rc = pyval.Str(row.Get("rc"))
		}
		words, _ := pyval.Join(declared.Get("argv"), " ")
		if words = pyval.Cut(words, 48); words == "" {
			words = "declared command"
		}
		counts = fmt.Sprintf("exit %s (%s)", rc, words)
	} else {
		ran := "?"
		if pyval.IsInt(row.Get("ran")) {
			ran = pyval.Str(row.Get("ran"))
		}
		counts = "Ran " + ran
		if s, ok := row.Get("skipped").(pyval.Int); ok && s.V.Sign() > 0 {
			counts += " (skipped=" + s.V.String() + ")"
		}
	}
	if unrun, ok := row.Get("unrun").(*pyval.Obj); ok && len(unrun.Keys) > 0 {
		needs, _ := pyval.Join(unrun.Get("needs"), ",")
		counts += fmt.Sprintf(" (UNRUN %s module(s), %s test(s) held back: no grant for %s)",
			pyval.Str(unrun.Get("modules")), pyval.Str(unrun.Get("tests")), needs)
	}
	repo := strings.TrimRight(pyOr(row.Get("repo_id"), ""), "/")
	room := pyval.Cut(repo[strings.LastIndex(repo, "/")+1:], 24)
	if room == "" {
		room = "?"
	}
	node := pyval.Cut(gateText(host.Get("node")), 24)
	if node == "" {
		node = "UNKNOWN"
	}
	scope := "custom"
	if pyval.Truth(row.Get("suite")) {
		scope = "whole-suite"
	}
	line := fmt.Sprintf("gate:%s | %s | host=%s | tree=%s | room=%s | %s | %s %s", pyOr(row.Get("id"), "?"),
		gateInterp(row), node, pyval.Cut(pyOr(row.Get("tree"), "?"), 12), room, scope, counts,
		pyOr(row.Get("status"), "UNKNOWN"))
	if pyval.Truth(row.Get("dirty")) || pyval.Truth(row.Get("dirty_after")) {
		line += " | DIRTY"
	}
	return line
}

// gateGit is gateread.git: (rc, stdout stripped) of git in repo, with no caller GIT_* variable but the ceiling.
func gateGit(repo string, args ...string) (int, string) {
	cmd := exec.Command("git", append([]string{"-C", repo}, args...)...)
	for _, kv := range os.Environ() {
		if !strings.HasPrefix(kv, "GIT_") || strings.HasPrefix(kv, "GIT_CEILING_DIRECTORIES=") {
			cmd.Env = append(cmd.Env, kv)
		}
	}
	if cmd.Env == nil {
		cmd.Env = []string{}
	}
	var out bytes.Buffer
	cmd.Stdout = &out
	rc := 0
	if err := cmd.Run(); err != nil {
		var exit *exec.ExitError
		if !errors.As(err, &exit) {
			return -1, ""
		}
		rc = exit.ExitCode()
	}
	return rc, strings.TrimFunc(out.String(), pyval.Space)
}

// gateStanding is fabd/gate.py standing: whether the receipt's head stands on this checkout's trunk, read now.
func gateStanding(row *pyval.Obj, cwd string) *pyval.Obj {
	answer := func(state string, ref, sha any, reason string) *pyval.Obj {
		out := pyval.NewObj()
		out.Set("state", state)
		out.Set("ref", ref)
		out.Set("ref_sha", sha)
		out.Set("reason", reason)
		return out
	}
	head, ok := row.Get("head").(string)
	if !ok || head == "" {
		return answer("unknown", nil, nil, "this receipt records no head")
	}
	ref := ""
	for _, r := range []string{"origin/main", "main", "origin/master", "master"} {
		if rc, _ := gateGit(cwd, "rev-parse", "--verify", "-q", r+"^{commit}"); rc == 0 {
			ref = r
			break
		}
	}
	if ref == "" {
		return answer("unknown", nil, nil, cwd+" has no trunk ref to measure against")
	}
	_, at := gateGit(cwd, "rev-parse", ref+"^{commit}")
	where := fmt.Sprintf("%s (%s)", ref, pyval.Cut(at, 12))
	state := "not-ancestor"
	if rc, _ := gateGit(cwd, "cat-file", "-e", head+"^{commit}"); rc != 0 {
		state = "unknown"
	} else if rc, _ := gateGit(cwd, "merge-base", "--is-ancestor", head, at); rc == 0 {
		state = "ancestor"
	} else if rc, cherry := gateGit(cwd, "cherry", at, head); rc == 0 && cherry != "" {
		state = "patch-equivalent"
		for _, l := range pyval.Splitlines(cherry) {
			if !strings.HasPrefix(l, "-") {
				state = "not-ancestor"
				break
			}
		}
	}
	reasons := map[string]string{ // gen 1 trunk_standing's sentences, word for word
		"ancestor": "its head is on " + where + " by ancestry",
		"patch-equivalent": "its head is not on " + where + " by ancestry, but the same CONTENT is — the normal shape " +
			"after a rebase, and the state an ancestry check would call missing",
		"not-ancestor": "neither its head nor its content is on " + where + " AS THIS REPO LAST SAW IT. That ref is a " +
			"remote-tracking SNAPSHOT and moves only on fetch, so a stale one reads exactly like unlanded work — run " +
			"`git fetch` and re-read before treating this as never landed",
		"unknown": "the comparison could not be made against " + where + " — the head may not have been fetched into " +
			"this repo, and a remote-run receipt records the build node's own worktree path, which does not exist here",
	}
	return answer(state, ref, at, reasons[state])
}

// gatePrintRow is fabd/gate.py print_row.
func gatePrintRow(w io.Writer, row *pyval.Obj, asJSON bool) {
	if asJSON {
		out := row.Clone()
		cwd, _ := os.Getwd()
		out.Set("standing_projection", gateStanding(row, cwd))
		timing := pyval.NewObj()
		timing.Set("state", "UNAVAILABLE")
		timing.Set("reason", "no module timing sibling is available")
		out.Set("module_timing", timing)
		fmt.Fprintln(w, pyval.Dumps(out, pyval.Opts{Indent: 1}))
		return
	}
	for _, key := range []string{"id", "ts", "status", "ran", "skipped", "detail", "head", "tree", "dirty", "repo_id",
		"label", "rc", "wall", "elapsed"} {
		v := row.Get(key)
		if v == nil {
			continue
		}
		shown := gateText(v)
		switch v.(type) {
		case bool, pyval.Int, float64:
			shown = pyval.Str(v)
		}
		fmt.Fprintf(w, "  %s %s\n", pyval.Left(key, 10), shown)
	}
	fmt.Fprintf(w, "  %s %s\n", pyval.Left("interpreter", 10), gateInterp(row))
	host, _ := row.Get("host").(*pyval.Obj)
	node := gateText(host.Get("node"))
	if node == "" {
		node = "UNKNOWN"
	}
	fmt.Fprintf(w, "  %s %s\n", pyval.Left("host", 10), node)
	var argv []string
	switch t := row.Get("argv").(type) {
	case []any:
		for _, a := range t {
			argv = append(argv, pyval.Str(a))
		}
	default:
		joined, _ := pyval.Join(t, " ")
		argv = []string{joined}
	}
	fmt.Fprintf(w, "  %s %s\n", pyval.Left("argv", 10), strings.Join(argv, " "))
	if tail, ok := row.Get("stderr_tail").(string); ok && row.Get("status") != "OK" {
		meta, _ := row.Get("stderr_tail_meta").(*pyval.Obj)
		label := "last lines of the kept output:"
		if pyval.Truth(meta.Get("truncated")) {
			total := ""
			if t, ok := meta.Get("total_bytes").(pyval.Int); ok {
				total = " (total " + t.V.String() + ")"
			}
			label = fmt.Sprintf("last %d bytes of a truncated read%s:", len(tail), total)
		}
		fmt.Fprintf(w, "  %s %s\n", pyval.Left("output", 10), label)
		lines := pyval.Splitlines(strings.TrimRight(tail, "\n"))
		if len(lines) > 20 {
			lines = lines[len(lines)-20:]
		}
		for _, l := range lines {
			fmt.Fprintln(w, "    "+l)
		}
	}
	fmt.Fprintln(w, "\n  "+gateEvidence(row))
}

// gateTake is fabd/gate.py _take: the first name before any --, removed; a valued one takes the next word, or name=V.
// err is the SystemExit text when a valued flag ends the line.
func gateTake(args []string, name string, valued bool) (rest []string, value string, found bool, err error) {
	for i, word := range args {
		if word == "--" {
			break
		}
		if word == name {
			if !valued {
				return append(append([]string(nil), args[:i]...), args[i+1:]...), "", true, nil
			}
			if i+1 >= len(args) {
				return args, "", false, fmt.Errorf("fab gate: %s needs a value", name)
			}
			return append(append([]string(nil), args[:i]...), args[i+2:]...), args[i+1], true, nil
		}
		if valued && strings.HasPrefix(word, name+"=") {
			return append(append([]string(nil), args[:i]...), args[i+1:]...), word[len(name)+1:], true, nil
		}
	}
	return args, "", false, nil
}

// cmdGateList is fabd/gate.py cmd_list.
func cmdGateList(args []string) int {
	args, _, asJSON, _ := gateTake(args, "--json", false)
	args, raw, found, err := gateTake(args, "--limit", true)
	if err != nil {
		fmt.Fprintln(os.Stderr, err)
		return 1
	}
	if !found {
		raw = "20"
	}
	limit, convErr := strconv.Atoi(raw)
	if len(args) > 0 || raw == "" || strings.Trim(raw, "0123456789") != "" {
		fmt.Fprintln(os.Stderr, "usage: fab gate list [--limit N] [--json]")
		return 2
	}
	if convErr != nil {
		limit = math.MaxInt
	}
	path, err := gateLedgerPath()
	if err != nil {
		fmt.Fprintln(os.Stderr, "fab gate: "+err.Error())
		return 1
	}
	rows := gateNewest(limit, path)
	w := bufio.NewWriter(os.Stdout)
	defer w.Flush()
	if asJSON {
		list := make([]any, len(rows))
		for i, r := range rows {
			list[i] = r
		}
		fmt.Fprintln(w, pyval.Dumps(list, pyval.Opts{Indent: 1}))
		return 0
	}
	if len(rows) == 0 {
		fmt.Fprintln(w, "fab gate: no minted receipts yet — `fab gate`")
	}
	for _, row := range rows {
		fmt.Fprintf(w, "%s  %s  %s %s\n", pyval.Str(row.Get("id")), pyval.Cut(pyval.Str(row.Get("ts")), 19),
			pyval.Left(pyval.Str(row.Get("status")), 7), gateEvidence(row))
	}
	return 0
}

// cmdGateShow is fabd/gate.py cmd_show.
func cmdGateShow(args []string) int {
	args, _, asJSON, _ := gateTake(args, "--json", false)
	if len(args) != 1 {
		fmt.Fprintln(os.Stderr, "usage: fab gate show ID [--json]")
		return 2
	}
	path, err := gateLedgerPath()
	if err != nil {
		fmt.Fprintln(os.Stderr, "fab gate: "+err.Error())
		return 1
	}
	row, why := gateFind(args[0], path)
	if why != "" {
		fmt.Fprintln(os.Stderr, "fab gate: "+why)
		return 1
	}
	w := bufio.NewWriter(os.Stdout)
	defer w.Flush()
	gatePrintRow(w, row, asJSON)
	return 0
}
