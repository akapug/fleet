package fabd

import (
	"context"
	"testing"
	"time"
)

// A silent master saw no hello. Only the fresh dial knows whether the write went out.
func TestSilentMasterFreshDialAcrossRestart(t *testing.T) {
	oldSSH, oldRedial := sshPath, drainRedial
	t.Cleanup(func() { sshPath, drainRedial = oldSSH, oldRedial })
	sshPath, drainRedial = "/bin/true", time.Millisecond
	b := &Binding{Gateway: &Door{Hosts: []string{"primary", "alternate"}, Port: "8724"}}
	if got, want := restartWait(b.Gateway), time.Duration(shipped["door_restart_wait_s"])*time.Second; got != want || want <= 0 {
		t.Fatalf("restart wait of a door that names none = %s; want the shipped %s", got, want)
	}
	for _, unsent := range []bool{true, false} {
		dials, writes := 0, 0
		_, err := throughDrain(context.Background(), b.Gateway, "project.onboard", func() (int, error) {
			return routeCall(b, "project.onboard", func(one *Binding) (int, error) {
				dials++
				switch dials {
				case 1:
					return 0, &silentMaster{path: t.TempDir() + "/master"}
				case 2:
					if !one.Gateway.NoMux {
						t.Fatal("expected a fresh dial")
					}
					if unsent {
						return 0, &Unreachable{Msg: "connection refused", Unsent: true, Closed: true}
					}
					writes++
					return 0, &Unreachable{Msg: "lost reply"}
				}
				writes++
				return 1, nil
			})
		})
		if (err == nil) != unsent || writes != 1 {
			t.Errorf("unsent=%v: %d dials, %d writes, err=%v; want one write and recovery only before send", unsent, dials, writes, err)
		}
	}
}
