package main

import "syscall"

// onStdin makes fd the process's fd 0, with no close-on-exec.
func onStdin(fd int) error { return syscall.Dup3(fd, 0, 0) }
