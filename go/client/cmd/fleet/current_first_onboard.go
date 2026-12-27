package main

import (
	"context"
	"fmt"
	"os"
	"os/exec"
	"strings"
)

func frontOnboard(project string) string {
	self, err := os.Executable()
	if err != nil {
		return fmt.Sprintf("the front was not asked to add it (%v)", err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), onboardTimeout)
	defer cancel()
	out, err := exec.CommandContext(ctx, self, "cli", "projects", "onboard", project, "--apply").CombinedOutput()
	if err == nil {
		return ""
	}
	if said := strings.TrimSpace(string(out)); said != "" {
		return said
	}
	return fmt.Sprintf("fleet projects onboard %s --apply: %v", project, err)
}
