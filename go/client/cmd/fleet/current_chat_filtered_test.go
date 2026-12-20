package main

import (
	"go/ast"
	"go/build"
	"go/parser"
	"go/token"
	"strings"
	"testing"
)

func TestCurrentChatFilteredNonLinuxDoesNotReadProc(t *testing.T) {
	ctx := build.Default
	ctx.GOOS = "darwin"
	ctx.GOARCH = "arm64"
	ctx.CgoEnabled = false
	pkg, err := ctx.ImportDir(".", 0)
	if err != nil {
		t.Fatalf("import cmd/fleet for darwin/arm64: %v", err)
	}
	fset := token.NewFileSet()
	var foundFile string
	var foundDecl *ast.FuncDecl
	for _, name := range pkg.GoFiles {
		f, err := parser.ParseFile(fset, name, nil, 0)
		if err != nil {
			t.Fatalf("parse %s: %v", name, err)
		}
		for _, d := range f.Decls {
			fn, ok := d.(*ast.FuncDecl)
			if ok && fn.Recv == nil && fn.Name.Name == "chatFiltered" {
				if foundDecl != nil {
					t.Fatalf("duplicate chatFiltered() for darwin: %s and %s", foundFile, name)
				}
				foundFile = name
				foundDecl = fn
			}
		}
	}
	if foundDecl == nil {
		t.Fatalf("darwin/arm64 build has no chatFiltered() declaration")
	}
	ast.Inspect(foundDecl.Body, func(n ast.Node) bool {
		switch x := n.(type) {
		case *ast.Ident:
			if x.Name == "procStat" {
				t.Errorf("darwin chatFiltered() in %s references Linux-only procStat", foundFile)
			}
		case *ast.BasicLit:
			if strings.Contains(x.Value, "/proc") {
				t.Errorf("darwin chatFiltered() in %s references /proc (%s)", foundFile, x.Value)
			}
		}
		return true
	})
}
