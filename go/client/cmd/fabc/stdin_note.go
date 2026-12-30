package main

import "os"

// A regular file with bytes in it, or a pipe with bytes already waiting, says so; /dev/null, a terminal, an empty pipe
// or any failure is silent.
func stdinNote() {
	st, err := os.Stdin.Stat()
	if err != nil {
		return
	}
	switch {
	case st.Mode().IsRegular():
		if st.Size() > 0 {
			stdinNoteSaid()
		}
	case st.Mode()&os.ModeNamedPipe != 0:
		if pipeHasPendingBytes() {
			stdinNoteSaid()
		}
	}
}

var stdinNoteSaid = func() {
	errf("the input on stdin does NOT go with the job (its stdin is empty): put it into a file of the checkout, or into the command with -c")
}
