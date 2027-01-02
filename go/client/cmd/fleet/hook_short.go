package main


import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"time"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/procs"
	"github.com/akapug/fleet/client/internal/sock"
)

const (
	defaultHookHelloMs = 2000
	hookPinFollowedEnv = "FLEET_HOOK_PIN_FOLLOWED"
)

type hookTiming struct {
	patienceMs int
	stopWaitMs int
}

// hookEventTimings mirrors shipped_fleet.json `seathooks.events` and `fleetd.hook_policy_seconds`
// with HELLO_MS=2000: patience = min(policy, timeout - 2*hello), stopWait = room when room > patience.
var hookEventTimings = map[string]hookTiming{
	"UserPromptSubmit":   {10000, 0},
	"PostToolUse":        {8000, 12000},
	"SubagentStop":       {3000, 0},
	"SubagentStart":      {6000, 0},
	"SessionStart":       {14000, 0},
	"Stop":               {20000, 0},
	"StopFailure":        {5000, 0},
	"PreToolUse":         {8000, 48000},
	"PreCompact":         {6000, 0},
	"SessionEnd":         {5000, 0},
	"PostToolUseFailure": {8000, 0},
	"PostCompact":        {5000, 0},
}

func hookTimingFor(event string) (hookTiming, bool) {
	if event == "" {
		return hookTiming{}, false
	}
	if event == "agy:PreInvocation" {
		return hookEventTimings["PreToolUse"], true
	}
	for _, prefix := range []string{"devin:", "agy:", "opencode:"} {
		if stripped, ok := strings.CutPrefix(event, prefix); ok {
			event = stripped
			break
		}
	}
	t, ok := hookEventTimings[event]
	return t, ok
}

// globalFromOwnRelease derives `<global>` when this binary lives at
// `<global>/artifacts/fleet/<channel>/releases/<sha>/bin/fleetc`, so an isolated-HOME seat still
// reaches its fleet's default seat socket without needing FLEET_HOME or --sock.
func globalFromOwnRelease() string {
	rel, err := ownRelease()
	if err != nil || filepath.Base(filepath.Dir(rel)) != "releases" {
		return ""
	}
	estate := filepath.Dir(filepath.Dir(rel))
	fleetDir := filepath.Dir(estate)
	if filepath.Base(fleetDir) != "fleet" {
		return ""
	}
	artifacts := filepath.Dir(fleetDir)
	if filepath.Base(artifacts) != "artifacts" {
		return ""
	}
	return filepath.Dir(artifacts)
}

func hookGlobalDir() string {
	if os.Getenv("FLEET_HOME") != "" || os.Getenv("MELD_HOME") != "" {
		if g, err := envhome.GlobalDir(); err == nil {
			return g
		}
	}
	if g := globalFromOwnRelease(); g != "" {
		return g
	}
	if g, err := envhome.GlobalDir(); err == nil {
		return g
	}
	return ""
}

// resolveHookDefaults fills omitted --sock, --timeout, --hello and stop-wait for `fleetc hook`.
// When --event is absent and --timeout is unset, opTimeoutMs's literal 2 s default stands unchanged.
func resolveHookDefaults(sockFlag string, timeoutFlag, helloFlag int, eventFlag string) (sockPath string, timeout, hello, stopWait time.Duration) {
	sockPath = sockFlag
	if sockPath == "" {
		if eventFlag != "" {
			if envSock := strings.TrimSpace(os.Getenv("FLEETD_SOCK")); envSock != "" {
				sockPath = envSock
			} else if global := hookGlobalDir(); global != "" {
				sockPath = filepath.Join(global, "fleetd-front", "run", "fleetd-seat.sock")
			}
		}
		if sockPath == "" {
			sockPath = sock.Resolve()
		}
	}
	timing, known := hookTimingFor(eventFlag)
	if timeoutFlag >= 0 {
		timeout = time.Duration(timeoutFlag) * time.Millisecond
	} else if known {
		timeout = time.Duration(timing.patienceMs) * time.Millisecond
	} else {
		timeout = time.Duration(opTimeoutMs(sockPath, "hook", timeoutFlag)) * time.Millisecond
	}
	if helloFlag > 0 {
		hello = time.Duration(helloFlag) * time.Millisecond
	} else if known {
		hello = min(time.Duration(defaultHookHelloMs)*time.Millisecond, timeout)
	} else {
		hello = timeout
	}
	if os.Getenv(stopWaitEnv) != "" {
		stopWait = envMs(stopWaitEnv, 0)
	} else if known {
		stopWait = time.Duration(timing.stopWaitMs) * time.Millisecond
	}
	return sockPath, timeout, hello, stopWait
}

func hookPinsCandidates(pinsFlag string) []string {
	if pinsFlag != "" {
		return []string{pinsFlag}
	}
	var out []string
	add := func(d string) {
		if d == "" {
			return
		}
		for _, prev := range out {
			if prev == d {
				return
			}
		}
		out = append(out, d)
	}
	if rel, err := ownRelease(); err == nil && filepath.Base(filepath.Dir(rel)) == "releases" {
		estate := filepath.Dir(filepath.Dir(rel))
		add(filepath.Join(filepath.Dir(estate), "front-seats"))
		add(filepath.Join(estate, "front-seats"))
	}
	if global := hookGlobalDir(); global != "" {
		add(filepath.Join(global, "artifacts", "fleet", "front-seats"))
	}
	return out
}

// tellOrca lets the small client beside this one tell Orca that the answer ended the turn (rust/crates/fleetc-hook `tell_orca`
// has the why and the rest of the conditions): most homes run this client as their hook.
func tellOrca(payload []byte, answer string) {
	var said struct {
		Continue *bool `json:"continue"`
	}
	if os.Getenv("ORCA_PANE_KEY")+os.Getenv("ORCA_AGENT_PANE") == "" || json.Unmarshal([]byte(answer), &said) != nil || said.Continue == nil || *said.Continue {
		return
	}
	tell := exec.Command(filepath.Join(filepath.Dir(ownExecutable()), "fleetc-hook"), "--turn-ended")
	tell.Stdin = bytes.NewReader(payload)
	tell.Env = append(os.Environ(), "ORCA_HOOK_AGENT_PID="+strconv.Itoa(os.Getppid()))
	if err := tell.Run(); err != nil {
		fmt.Fprintln(os.Stderr, "fleetc: Orca was not told that the turn ended:", err)
	}
}

func ownExecutable() string {
	if exe, err := os.Readlink("/proc/self/exe"); err == nil {
		return exe
	}
	if exe, err := os.Executable(); err == nil {
		return exe
	}
	return ""
}

// followHookPin execs a door-pinned seat's `<pin>/bin/fleetc` when `front-seats/<seat>` points to
// a different binary than the running one. On the common path (no pin, or pin -> live -> same
// binary), os.SameFile returns immediately with zero extra processes. Passes resolved explicit
// flags and env vars so a pin pointing to an older release works unchanged.
func followHookPin(pinsFlag, sockPath string, timeout, hello, stopWait time.Duration, eventFlag, lost string, tail []string) {
	if eventFlag == "" || os.Getenv(hookPinFollowedEnv) != "" {
		return
	}
	seat := os.Getenv("FLEET_CHAT_NAME")
	if seat == "" || strings.ContainsAny(seat, "/\x00") || seat == "." || seat == ".." {
		return
	}
	ownExe := ownExecutable()
	var ownInfo os.FileInfo
	if ownExe != "" {
		ownInfo, _ = os.Stat(ownExe)
	}
	for _, dir := range hookPinsCandidates(pinsFlag) {
		pin := filepath.Join(dir, seat)
		info, err := os.Lstat(pin)
		if err != nil || info.Mode()&os.ModeSymlink == 0 {
			continue
		}
		target := filepath.Join(pin, "bin", "fleetc")
		tInfo, err := os.Stat(target)
		if err != nil || !tInfo.Mode().IsRegular() || tInfo.Mode()&0o111 == 0 {
			return
		}
		if ownInfo != nil && os.SameFile(ownInfo, tInfo) {
			return
		}
		argv := []string{
			target, "hook",
			"--event", eventFlag,
			"--sock", sockPath,
			"--timeout", strconv.FormatInt(timeout.Milliseconds(), 10),
			"--hello", strconv.FormatInt(hello.Milliseconds(), 10),
		}
		if lost != "" {
			argv = append(argv, "--lost", lost)
		}
		if len(tail) > 0 {
			argv = append(argv, "--")
			argv = append(argv, tail...)
		}
		env := append([]string{}, os.Environ()...)
		env = append(env, hookPinFollowedEnv+"=1")
		if os.Getenv("FLEET_HOOK_PATIENCE_MS") == "" {
			env = append(env, "FLEET_HOOK_PATIENCE_MS="+strconv.FormatInt(timeout.Milliseconds(), 10))
		}
		if os.Getenv(restartWaitEnv) == "" {
			env = append(env, restartWaitEnv+"="+strconv.FormatInt(restartWait().Milliseconds(), 10))
		}
		if stopWait > 0 && os.Getenv(stopWaitEnv) == "" {
			env = append(env, stopWaitEnv+"="+strconv.FormatInt(stopWait.Milliseconds(), 10))
		}
		env = procs.ForChild(env)
		_ = syscall.Exec(target, argv, env)
		return
	}
}
