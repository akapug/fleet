package sock

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// danger: refusal: an agent starts the server its owner has just stopped, or, after a crash, takes it for stopped on purpose
// and nobody starts it again.
func TestAServerStoppedOnPurposeIsNotStartedByAnAgent(t *testing.T) {
	const since = 1798272000.5
	at := time.UnixMilli(1798272000500).Local().Format("2006-01-02 15:04 MST")
	record := func(phase, asked, boot string) string {
		return fmt.Sprintf(`{"pid":4194305,"boot_id":%q,"start_ticks":1,"phase":%q,"since":%f,"asked":%q}`, boot, phase, since, asked)
	}
	for name, tc := range map[string]struct {
		record  string
		stopped bool
	}{
		"Ctrl-C":                            {record("stopping", "interrupt", bootID()), true},
		"Ctrl-C, then the machine went off": {record("stopping", "interrupt", "another-boot"), true},
		"a plain kill":                      {record("stopping", "terminate", bootID()), true},
		"the machine went down":             {record("stopping", "terminate", "another-boot"), false},
		"a crash":                           {record("ready", "", bootID()), false},
		"a stop of an older server":         {record("stopping", "", bootID()), false},
		"no mark there":                     {"", false},
		"a mark that does not read":         {record("stopping", "interrupt", bootID())[:60], false},
		"a word nobody knows":               {record("stopping", "sleep", bootID()), false},
	} {
		t.Run(name, func(t *testing.T) {
			root := t.TempDir()
			if tc.record != "" {
				if err := os.WriteFile(filepath.Join(root, phaseFile), []byte(tc.record), 0o600); err != nil {
					t.Fatal(err)
				}
			}
			path := filepath.Join(root, "run", "fleetd.sock")
			saved := WhoStarts
			t.Cleanup(func() { WhoStarts = saved })
			for _, person := range []bool{false, true} {
				WhoStarts = func(p string) *ServerDown {
					return &ServerDown{Start: "fleetd", Stopped: StoppedAt(p), Person: person}
				}
				_, err := Dial(path, time.Second)
				if err == nil {
					t.Fatal("a dial with no server answered")
				}
				said := err.Error()
				if tells := strings.Contains(said, "Next: fleetd"); tells != (person || !tc.stopped) {
					t.Errorf("person %v: names the start command: %v: %s", person, tells, said)
				}
				if strings.Contains(said, at) != tc.stopped || strings.Contains(said, "do not start it") != (tc.stopped && !person) {
					t.Errorf("person %v: %s", person, said)
				}
				if strings.Contains(said, "a person") {
					t.Errorf("names somebody the record does not know: %s", said)
				}
				if strings.Contains(said, "connect:") {
					t.Errorf("a raw socket error: %s", said)
				}
			}
		})
	}
}
