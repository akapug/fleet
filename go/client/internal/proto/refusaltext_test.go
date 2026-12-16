package proto

// fleet/naive5: `fab task show` printed "fab: unsupported_operation: " with nothing after the colon.
// fleetd's own refusals carry only their reason; these pin that the client always says what one means.

import (
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"
)

func TestEveryServerRefusalReadsWithAReason(t *testing.T) {
	refusal := regexp.MustCompile(`Refusal\("([a-z_]+)"\)`)
	codes := map[string]bool{}
	files, err := filepath.Glob(filepath.Join("..", "..", "..", "fleetd", "*.py"))
	if err != nil || len(files) == 0 {
		t.Fatalf("no fleetd sources to read (%v)", err)
	}
	for _, path := range files {
		raw, err := os.ReadFile(path)
		if err != nil {
			t.Fatal(err)
		}
		for _, m := range refusal.FindAllStringSubmatch(string(raw), -1) {
			codes[m[1]] = true
		}
	}
	if !codes["unsupported_operation"] || len(codes) < 10 {
		t.Fatalf("read %d refusal reasons from fleetd: the scan matched too little", len(codes))
	}
	for code := range codes {
		text := Response{Error: code}.Text()
		if _, ok := RefusalMeaning[code]; !ok {
			t.Errorf("fleetd refuses with %q and the client has no meaning for it: it prints %q", code, text)
		}
		if strings.HasSuffix(strings.TrimSpace(text), ":") || len(text) < len(code)+20 {
			t.Errorf("%q reads as %q: a refusal with no reason", code, text)
		}
	}
	for _, r := range []Response{{}, {Error: "some_new_code"}, {Error: "x", Detail: "why"}} {
		if text := r.Text(); text == "" || strings.HasSuffix(text, ": ") {
			t.Errorf("%+v reads as %q", r, text)
		}
	}
}

// No client prints a reply's code and detail by hand: Text is the one rendering, so an empty detail
// can never leave a bare colon behind.
func TestNoClientFormatsARefusalByHand(t *testing.T) {
	byHand := regexp.MustCompile(`\.Error\s*[,+]\s*("[^"]*"\s*,\s*)?\w+\.Detail|\.Error\+":"`)
	root := filepath.Join("..", "..")
	scanned := 0
	err := filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() || !strings.HasSuffix(path, ".go") || strings.HasSuffix(path, "_test.go") {
			return err
		}
		raw, err := os.ReadFile(path)
		if err != nil {
			return err
		}
		scanned++
		for i, line := range strings.Split(string(raw), "\n") {
			if byHand.MatchString(line) && !strings.Contains(line, "hookcount.") && !hookDeadlineLedger(path, line) {
				t.Errorf("%s:%d formats a refusal by hand; use Response.Text(): %s", path, i+1, strings.TrimSpace(line))
			}
			if bareCode(path, line) {
				t.Errorf("%s:%d prints a refusal's code without its reason; use Response.Text(): %s", path, i+1, strings.TrimSpace(line))
			}
		}
		return nil
	})
	if err != nil || scanned < 20 {
		t.Fatalf("scanned %d client files (%v)", scanned, err)
	}
}

// fleet/naive5, 11-06: a meld block refused with block_refused printed "fleetd refused this block: block_refused" and
// no reason, because the client printed resp.Error alone while fleetd had sent the parser's words in detail. A reply's
// code may be compared or counted (hookcount), but it reaches a person only through Text.
var codeRead = regexp.MustCompile(`\.Error([^(A-Za-z_]|$)`)
var netErrorDeclaration = regexp.MustCompile(`^var\s+\w+\s+net\.Error$`)
var deadlineLedgerCall = regexp.MustCompile(`^unread\(path,\s*event,\s*payload,\s*resp\.Error,\s*resp\.Detail,\s*began\)$`)

// The hook deadline path records the original code/detail in the same ledger as
// other hook misses; it is not a user-facing refusal renderer (task/10251).
func hookDeadlineLedger(path, line string) bool {
	return strings.HasSuffix(filepath.ToSlash(path), "cmd/fleet/main.go") && deadlineLedgerCall.MatchString(strings.TrimSpace(line))
}

func bareCode(path, line string) bool {
	code := strings.TrimSpace(line)
	// A net.Error type declaration does not read a response's Error field.
	// The hook miss line is the one code-only print, pinned by its own contract tests (task/10251).
	if strings.HasPrefix(code, "//") || strings.Contains(code, "hookcount") || filepath.Base(path) == "proto.go" ||
		netErrorDeclaration.MatchString(code) || hookDeadlineLedger(path, line) {
		return false
	}
	for _, at := range codeRead.FindAllStringIndex(line, -1) {
		rest := strings.TrimLeft(line[at[0]+len(".Error"):], " ")
		if !strings.HasPrefix(rest, "==") && !strings.HasPrefix(rest, "!=") && !strings.HasPrefix(rest, "}.Text()") {
			return true
		}
	}
	return false
}

func TestHookLedgerExceptionDoesNotExemptUserFacingCodes(t *testing.T) {
	path := "../../cmd/fleet/main.go"
	ledger := "unread(path, event, payload, resp.Error, resp.Detail, began)"
	if !hookDeadlineLedger(path, ledger) || bareCode(path, ledger) {
		t.Fatal("hook deadline ledger must retain the original code and detail")
	}
	for _, line := range []string{
		`fmt.Fprintln(os.Stderr, resp.Error)`,
		`fmt.Fprintf(os.Stderr, "%s: %s", resp.Error, resp.Detail)`,
		`unread(path, event, payload, resp.Error, resp.Detail, began); fmt.Print(resp.Error)`,
	} {
		if hookDeadlineLedger(path, line) || !bareCode(path, line) {
			t.Errorf("user-facing code escaped the audit: %s", line)
		}
	}
	if hookDeadlineLedger("cmd/fleet/chatmeld.go", ledger) {
		t.Fatal("the hook ledger exception must not apply to another client")
	}
}

func TestABareCodeIsCaught(t *testing.T) {
	for line, want := range map[string]bool{
		`	fmt.Fprintln(os.Stderr, "fleet chat: fleetd refused this block:", resp.Error)`: true,
		`	msg := resp.Error`:                   true,
		`	if reply.Error == "not_your_lane" {`: false,
		`	return fmt.Errorf("x: %s", proto.Response{Error: ack.Error}.Text())`: false,
		`	fmt.Fprintln(os.Stderr, "x:", err.Error())`:                          false,
		`	var ne net.Error`:                                             false,
		`	fmt.Fprintln(os.Stderr, resp.Error)`:                          true,
		`	unread(path, event, payload, resp.Error, resp.Detail, began)`: true,
	} {
		if got := bareCode("cmd/fleet/chatmeld.go", line); got != want {
			t.Errorf("bareCode(%q) = %v, want %v", line, got, want)
		}
	}
}
