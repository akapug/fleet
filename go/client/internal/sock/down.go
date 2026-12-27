package sock

import (
	"os"
	"os/exec"
	"runtime"
	"strings"
	"time"
)

// ServerDown is a call that never left, for no server runs. Its words are the one place that says so, for every verb: a
// dial that finds nobody says them too (DialError.Error).
type ServerDown struct {
	Start   string    // the command that starts this server; "": this program does not know it
	Stopped time.Time // when a person stopped it on purpose; zero: it ended by itself, or nobody knows
	Person  bool      // a person's own terminal reads this
}

func (d *ServerDown) Error() string {
	const lost = "so this call did not reach it"
	if !d.Stopped.IsZero() {
		at := d.Stopped.Local().Format("2006-01-02 15:04 MST")
		if !d.Person {
			return "a person stopped this server at " + at + ", " + lost + ". Ask them, do not start it"
		}
		return "fleet's server was stopped on purpose at " + at + ", " + lost + d.next()
	}
	return "fleet's server does not run, " + lost + d.next()
}

func (d *ServerDown) next() string {
	if d.Start == "" {
		return ""
	}
	return ". Next: " + d.Start + ", then the same words again"
}

// WhoStarts is set by a program that knows how this server is started and who asks. Its nil answer: something is on it
// (a stop or a start under way, the service manager).
var WhoStarts = func(sockPath string) *ServerDown {
	if HasProcess(sockPath) {
		return nil
	}
	return &ServerDown{Stopped: StoppedAt(sockPath)}
}

// PlainDials keeps the dial's own error: a hook's line goes to its harness, and it has no time to ask a service manager.
var PlainDials bool

// words says for a person or an agent what a dial that found nobody means.
func (e *DialError) words() string {
	if PlainDials || e.Hello || !NobodyListens(e.Err) {
		return e.Err.Error()
	}
	if down := WhoStarts(e.Path); down != nil {
		return down.Error()
	}
	return "fleet's server is between a stop and a start, so this call did not reach it. Next: the same words again in a moment (" +
		e.Err.Error() + ")"
}

// StoppedAt is when the server of this socket was stopped on purpose, or zero. The server leaves the mark in its phase
// record (rust fleetd-front phase.rs `asked`), and its next start takes it away. Whatever does not read is no mark. A
// machine that goes down ends every program with the signal of a plain kill, so that one counts in the same boot only;
// Ctrl-C is a person in every boot.
func StoppedAt(sockPath string) time.Time {
	rec, ok := readPhase(sockPath)
	if !ok || rec.Phase != phaseStopping || rec.Since <= 0 ||
		rec.Asked != "interrupt" && (rec.Asked != "terminate" || rec.BootID == "" || rec.BootID != bootID()) {
		return time.Time{}
	}
	return time.UnixMilli(int64(rec.Since * 1000))
}

// bootID is this boot's id, as the server writes it (phase.rs read_kernel_boot_id). "": not known.
func bootID() string {
	if runtime.GOOS == "linux" {
		raw, _ := os.ReadFile("/proc/sys/kernel/random/boot_id")
		return strings.TrimSpace(string(raw))
	}
	raw, _ := exec.Command("/usr/sbin/sysctl", "-n", "kern.bootsessionuuid").Output()
	return strings.TrimSpace(string(raw))
}
