package main

// The {stdout, stderr, exit} read reply had three byte-identical decoders: cmd/fleet/taskread.go,
// cmd/fleet/workread.go and cmd/fabc/reads.go each declared the same three-pointer struct, validated
// the same three members and the same 0..255 exit bound, and printed the same two streams. The
// copies could drift on the bound (a signal or a negative exit is not an exit status this client may
// pass on) and on which members are required. ReadAnswer/DecodeReadAnswer is the one owner now.
//
// This guard parses every Go source under client/ for the shape and fails on a second copy. It is a
// source scan, not a call-graph read: a new reader that spells the struct itself is exactly the
// regression it must catch, and it would be invisible to a test that only exercised the three
// current callers.

import (
	"go/ast"
	"go/parser"
	"go/token"
	"io/fs"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

// stdinAnswerShape reports whether a struct type declares all three of the read reply's members with
// their wire tags: stdout, stderr and exit. A struct carrying only one of them (store.go's answer
// carries stdout/stderr/rc, holds.go's carries stderr) is a different reply and is not this shape.
func stdinAnswerShape(st *ast.StructType) bool {
	// The Go spelling of each wire member: the reply's struct names them with a capital.
	goName := map[string]string{"stdout": "Stdout", "stderr": "Stderr", "exit": "Exit"}
	seen := map[string]bool{}
	for _, field := range st.Fields.List {
		if len(field.Names) == 0 {
			continue
		}
		tag := ""
		if field.Tag != nil {
			tag = field.Tag.Value
		}
		for _, name := range field.Names {
			for member, spelled := range goName {
				if name.Name == spelled && strings.Contains(tag, `json:"`+member+`"`) {
					seen[member] = true
				}
			}
		}
	}
	return seen["stdout"] && seen["stderr"] && seen["exit"]
}

// copiesOfReadAnswer walks root and answers every file:line that declares the read reply's shape,
// except the owner itself (proto.go). It is the whole guard; the test below runs it on the real tree
// and on a planted copy.
func copiesOfReadAnswer(t *testing.T, root string) []string {
	t.Helper()
	fset := token.NewFileSet()
	var found []string
	scanned := 0
	err := filepath.WalkDir(root, func(path string, d fs.DirEntry, err error) error {
		if err != nil || d.IsDir() || !strings.HasSuffix(path, ".go") || strings.HasSuffix(path, "_test.go") {
			return err
		}
		scanned++
		file, err := parser.ParseFile(fset, path, nil, 0)
		if err != nil {
			return err
		}
		ast.Inspect(file, func(n ast.Node) bool {
			st, ok := n.(*ast.StructType)
			if !ok || !stdinAnswerShape(st) {
				return true
			}
			// The owner's own declaration is the one allowed copy.
			if filepath.Base(path) == "proto.go" && filepath.Base(filepath.Dir(path)) == "proto" {
				return true
			}
			found = append(found, fset.Position(st.Pos()).String())
			return true
		})
		return nil
	})
	if err != nil {
		t.Fatalf("walk %s: %v", root, err)
	}
	if scanned < 20 {
		t.Fatalf("scanned %d Go files under %s: the guard would see nothing", scanned, root)
	}
	return found
}

// TestNoSecondReadAnswerDecoder: the read reply is decoded in one place. A second struct with the
// same three members and tags is the copy this guard exists to refuse.
func TestNoSecondReadAnswerDecoder(t *testing.T) {
	root := filepath.Join("..", "..")
	if copies := copiesOfReadAnswer(t, root); len(copies) != 0 {
		t.Fatalf("the {stdout, stderr, exit} read reply is declared outside proto.ReadAnswer at %v; "+
			"decode it with proto.DecodeReadAnswer instead of a second copy", copies)
	}
}

// TestTheGuardSeesAPlantedCopy is the control: the same scan, run on a tree where a copy IS planted,
// must report it. Without this, a guard whose matcher had gone inert would pass the test above by
// seeing nothing at all.
func TestTheGuardSeesAPlantedCopy(t *testing.T) {
	dir := t.TempDir()
	// A planted copy in a package that is not proto, spelled exactly as the three cured copies were.
	planted := `package elsewhere

type output struct {
	Stdout *string ` + "`json:\"stdout\"`" + `
	Stderr *string ` + "`json:\"stderr\"`" + `
	Exit   *int    ` + "`json:\"exit\"`" + `
}
`
	if err := os.WriteFile(filepath.Join(dir, "planted.go"), []byte(planted), 0o600); err != nil {
		t.Fatal(err)
	}
	// The scan refuses a tree it read too little of; plant enough files to clear that floor.
	for i := 0; i < 25; i++ {
		name := filepath.Join(dir, "filler"+string(rune('a'+i))+".go")
		if err := os.WriteFile(name, []byte("package elsewhere\n"), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	copies := copiesOfReadAnswer(t, dir)
	if len(copies) != 1 {
		t.Fatalf("the guard reported %v for a planted copy; want exactly one", copies)
	}
}

// TestTheOwnerDecodesAndRefuses: the owner's own contract, so the guard above is not the only thing
// pinning the shape. Every member is required, and the exit bound is 0..255.
func TestTheOwnerDecodesAndRefuses(t *testing.T) {
	good := []byte(`{"stdout":"out","stderr":"err","exit":2}`)
	answer, err := proto.DecodeReadAnswer(good)
	if err != nil {
		t.Fatalf("a well-formed reply was refused: %v", err)
	}
	var out, errOut strings.Builder
	if code := answer.Print(&out, &errOut); code != 2 || out.String() != "out" || errOut.String() != "err" {
		t.Fatalf("Print answered %d %q %q; want 2 \"out\" \"err\"", code, out.String(), errOut.String())
	}
	for _, bad := range []string{
		`{"stderr":"e","exit":0}`,                // no stdout
		`{"stdout":"o","exit":0}`,                // no stderr
		`{"stdout":"o","stderr":"e"}`,            // no exit
		`{"stdout":"o","stderr":"e","exit":-1}`,  // below the bound
		`{"stdout":"o","stderr":"e","exit":256}`, // above the bound
		`not json`,
	} {
		if _, err := proto.DecodeReadAnswer([]byte(bad)); err != proto.ErrInvalidRead {
			t.Errorf("%s decoded as %v; want ErrInvalidRead", bad, err)
		}
	}
}
