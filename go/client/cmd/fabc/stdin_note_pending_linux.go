//go:build linux

package main

import (
	"os"
	"syscall"
	"unsafe"
)

// fionread is the Linux ioctl number for "how many bytes can be read now without blocking". Go's syscall package does
// not export it as a named constant, so it is spelled here (linux/asm-generic ioctl numbering).
const fionread = 0x541b

// pipeHasPendingBytes says whether bytes already wait on stdin's pipe, without reading them and without waiting: an
// ioctl FIONREAD on fd 0. An empty pipe (the common agent shell), a character device or any failure is false.
func pipeHasPendingBytes() bool {
	var n int32
	_, _, errno := syscall.Syscall(syscall.SYS_IOCTL, os.Stdin.Fd(), fionread, uintptr(unsafe.Pointer(&n)))
	return errno == 0 && n > 0
}
