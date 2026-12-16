// projectmap preserves the isolated command's spelling; fleetc map is the agent front.
package main

import (
	"io"
	"os"

	"github.com/akapug/fleet/client/internal/projectmap"
)

func run(args []string, out, errOut io.Writer) int { return projectmap.Run(args, out, errOut) }

func main() { os.Exit(run(os.Args[1:], os.Stdout, os.Stderr)) }
