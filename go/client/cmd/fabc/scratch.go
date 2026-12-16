package main

// Placement, archive listing and explicit restore have native owners. Reclamation keeps its
// current writer until its archive and liveness contracts move together.
func cmdScratch(argv []string) int {
	owner := "scratch.py"
	if len(argv) > 0 && argv[0] == "restore" {
		owner = "scratch_restore.py"
	} else if len(argv) > 0 && argv[0] == "evicted" {
		owner = "scratch_archive.py"
	}
	return execPython(owner, argv)
}
