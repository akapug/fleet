//go:build linux

package main

import (
	"fmt"
	"io"
	"os"
	"os/exec"
	"strings"
	"testing"
)

func TestProcSessionMatchesProcStat(t *testing.T) {
	for _, pid := range []int{os.Getpid(), os.Getppid()} {
		if pid <= 0 {
			continue
		}
		_, want, err := procStat(pid)
		if err != nil {
			t.Fatalf("procStat(%d) failed: %v", pid, err)
		}
		got, ok := procSession(pid)
		if !ok || got != want {
			t.Fatalf("procSession(%d) = (%d, %t), want (%d, true)", pid, got, ok, want)
		}
	}
	for _, bad := range []int{0, -1} {
		if sess, ok := procSession(bad); ok || sess != 0 {
			t.Fatalf("procSession(%d) = (%d, %t), want (0, false)", bad, sess, ok)
		}
	}
	// A reaped child pid must return (0, false) via ESRCH without error.
	cmd := exec.Command(os.Args[0], "-test.run=^TestChatFilteredHoldPipeHelper$")
	cmd.Env = append(os.Environ(), "FLEET_CHATFILTERED_HOLD_PIPE=exit")
	if err := cmd.Run(); err != nil {
		t.Fatalf("helper exit run: %v", err)
	}
	deadPID := cmd.Process.Pid
	if sess, ok := procSession(deadPID); ok || sess != 0 {
		t.Fatalf("procSession(reaped pid %d) = (%d, %t), want (0, false)", deadPID, sess, ok)
	}
}

func TestChatFilteredHoldPipeHelper(t *testing.T) {
	mode := os.Getenv("FLEET_CHATFILTERED_HOLD_PIPE")
	if mode == "" {
		return
	}
	if mode == "exit" {
		os.Exit(0)
	}
	// Signal readiness by closing fd 3 (ExtraFiles[0]), then hold stdin open until EOF.
	ready := os.NewFile(3, "ready")
	if ready != nil {
		_ = ready.Close()
	}
	_, _ = io.Copy(io.Discard, os.Stdin)
	os.Exit(0)
}

func TestChatFilteredDetectsPipedPeerAndIgnoresUnpiped(t *testing.T) {
	origStdout := os.Stdout
	defer func() { os.Stdout = origStdout }()

	// 1. A pipe whose read end is held only by this process is not filtered by another program.
	rOwn, wOwn, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer rOwn.Close()
	defer wOwn.Close()
	os.Stdout = wOwn
	if got := chatFiltered(); got != "" {
		t.Fatalf("self-held pipe reported filtered: %q", got)
	}

	// A process of this session that has ended and is not yet collected filters nothing, though its fd folder is refused.
	ended := exec.Command(os.Args[0], "-test.run=^TestChatFilteredHoldPipeHelper$")
	ended.Env = append(os.Environ(), "FLEET_CHATFILTERED_HOLD_PIPE=exit")
	goneR, goneW, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer goneR.Close()
	ended.ExtraFiles = []*os.File{goneW}
	if err := ended.Start(); err != nil {
		t.Fatal(err)
	}
	_ = goneW.Close()
	_, _ = io.ReadAll(goneR) // its files close after its memory is given up
	got := chatFiltered()
	_ = ended.Wait()
	if got != "" {
		t.Fatalf("an ended process reported as a filter: %q", got)
	}

	// 2. A pipe whose read end is held by a peer process in the same session IS detected.
	rPeer, wPeer, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer wPeer.Close()
	readyR, readyW, err := os.Pipe()
	if err != nil {
		rPeer.Close()
		t.Fatal(err)
	}
	defer readyR.Close()

	cmd := exec.Command(os.Args[0], "-test.run=^TestChatFilteredHoldPipeHelper$")
	cmd.Env = append(os.Environ(), "FLEET_CHATFILTERED_HOLD_PIPE=hold")
	cmd.Stdin = rPeer
	cmd.ExtraFiles = []*os.File{readyW}
	if err := cmd.Start(); err != nil {
		rPeer.Close()
		readyW.Close()
		t.Fatal(err)
	}
	// Close parent copies so only the child holds rPeer and closing readyW signals readiness.
	_ = rPeer.Close()
	_ = readyW.Close()
	// Deterministic readiness barrier (no sleep): blocks until helper closes fd 3.
	_, _ = io.ReadAll(readyR)

	os.Stdout = wPeer
	got = chatFiltered()
	_ = wPeer.Close()
	if err := cmd.Wait(); err != nil {
		t.Fatalf("helper wait: %v", err)
	}

	wantSub := fmt.Sprintf("its output is piped to another program (pid %d)", cmd.Process.Pid)
	if !strings.Contains(got, wantSub) {
		t.Fatalf("chatFiltered() = %q, want substring %q", got, wantSub)
	}
}
