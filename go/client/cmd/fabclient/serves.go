package fabclient

import (
	"errors"
	"slices"
	"strconv"
)

func parseHubPorts(raw []string) ([]int, error) {
	if len(raw) == 0 {
		return nil, nil
	}
	seen := map[int]bool{}
	ports := make([]int, 0, len(raw))
	for _, p := range raw {
		if len(p) == 0 || len(p) > 5 {
			return nil, errors.New("fab: --hub-port needs a TCP port from 1 to 65535")
		}
		for i := 0; i < len(p); i++ {
			if p[i] < '0' || p[i] > '9' {
				return nil, errors.New("fab: --hub-port needs a TCP port from 1 to 65535")
			}
		}
		n, err := strconv.Atoi(p)
		if err != nil || n < 1 || n > 65535 {
			return nil, errors.New("fab: --hub-port needs a TCP port from 1 to 65535")
		}
		if !seen[n] {
			seen[n] = true
			ports = append(ports, n)
		}
	}
	slices.Sort(ports)
	return ports, nil
}
