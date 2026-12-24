package main

import (
	"os"
	"path/filepath"
	"syscall"
)

// releaseFabd is the fabd shipped beside this client: <release>/bin/fabc-client -> <release>/bin/fabd. Pure, so a test
// pins the layout without exec.
func releaseFabd(binary string) string { return filepath.Join(filepath.Dir(binary), "fabd") }

func execFabd(verb string, argv []string) int {
	binary, err := releaseBinary()
	if err != nil {
		return die(err.Error())
	}
	fabd := releaseFabd(binary)
	if err := syscall.Exec(fabd, append([]string{fabd, verb}, argv...), os.Environ()); err != nil {
		return die(fabd + ": " + err.Error())
	}
	return 2
}
