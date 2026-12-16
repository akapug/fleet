package main

// Every release spelling reaches the native parser. It owns implicit status,
// the nightly and timer flags; unknown spellings never reach an old owner.
func cmdRelease(argv []string) int { return execPython("releaseverb.py", argv) }
