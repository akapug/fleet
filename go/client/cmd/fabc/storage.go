package main

// Storage measurement is an explicit local owner, not a job-dispatch fallback.
// Its Python probe and its snapshot reader travel in this sealed release.
func cmdStorageMatrix(argv []string) int { return execPython("storage_matrix.py", argv) }
