package fabclient

import (
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
)

const mirrorUsage = "usage: fab mirror ensure [--repo R [--json] | --all] | status [--repo R] [--probe] [--json] | timer | refresh [--repo R]"

// cmdMirror delegates `fab mirror <args...>` to the sibling `fabd` binary (`fabd mirror <args...>`)
// forwarding stdin, stdout, stderr, and the exact process exit code.
func cmdMirror(args []string) int {
	if len(args) > 0 && args[0] == "help" {
		fmt.Println(mirrorUsage)
		return 0
	}
	for i := 0; i < len(args); i++ {
		a := args[i]
		if a == "--" {
			break
		}
		if a == "--repo" {
			i++
			continue
		}
		if a == "-h" || a == "--help" {
			fmt.Println(mirrorUsage)
			return 0
		}
	}
	fabdBin, err := resolveFabdBin()
	if err != nil {
		fmt.Fprintf(os.Stderr, "fab mirror: %v\n", err)
		return 1
	}
	cmdArgs := make([]string, 0, len(args)+1)
	cmdArgs = append(cmdArgs, "mirror")
	cmdArgs = append(cmdArgs, args...)
	cmd := exec.Command(fabdBin, cmdArgs...)
	cmd.Stdin = os.Stdin
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	if err := cmd.Run(); err != nil {
		var exitErr *exec.ExitError
		if errors.As(err, &exitErr) {
			if code := exitErr.ExitCode(); code >= 0 {
				return code
			}
			return 1
		}
		fmt.Fprintf(os.Stderr, "fab mirror: %v\n", err)
		return 1
	}
	return 0
}

func resolveFabdBin() (string, error) {
	exe, _ := os.Executable()
	return resolveFabdBinFrom(os.Getenv("FABD_BIN"), exe)
}

func resolveFabdBinFrom(envBin, exePath string) (string, error) {
	if bin := strings.TrimSpace(envBin); bin != "" {
		return bin, nil
	}
	if exePath != "" {
		cand := filepath.Join(filepath.Dir(exePath), "fabd")
		if isExecutableFile(cand) {
			return cand, nil
		}
		if realExe, err := filepath.EvalSymlinks(exePath); err == nil && realExe != "" && realExe != exePath {
			realCand := filepath.Join(filepath.Dir(realExe), "fabd")
			if isExecutableFile(realCand) {
				return realCand, nil
			}
		}
	}
	if found, err := exec.LookPath("fabd"); err == nil {
		return found, nil
	}
	return "", fmt.Errorf("cannot locate fabd binary (checked sibling of %q and PATH)", exePath)
}

func isExecutableFile(path string) bool {
	info, err := os.Stat(path)
	if err != nil || info.IsDir() {
		return false
	}
	return info.Mode()&0o111 != 0
}
