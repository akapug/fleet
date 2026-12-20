package main

import (
	"os"
	"path/filepath"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/jobroot"
)

func rememberJobRoot(jobID, root string, binding *fabd.Binding) {
	if root == "" {
		root = os.Getenv("FABD_CLIENT_ROOT")
	}
	if root == "" || jobID == "" {
		return
	}
	abs, err := filepath.Abs(root)
	if err != nil {
		return
	}
	bound := map[string]string{}
	if os.Getenv("FABD_PROJECT") != "" && binding != nil && binding.Project != "" && binding.Repo != "" {
		bound = map[string]string{"FABD_PROJECT": binding.Project, "FABD_REPO": binding.Repo}
	}
	state, err := envhome.FabStateDir()
	if err != nil {
		return
	}
	_ = jobroot.Write(filepath.Join(state, "job-roots.json"), jobID, abs, bound)
}
