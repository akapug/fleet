//go:build !linux

package main

func pipeHasPendingBytes() bool { return false }
