package main


import (
	"encoding/json"
	"fmt"
	"log/syslog"
	"os"
	"path/filepath"
	"strings"
	"syscall"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/fabsettings"
)

const (
	cushionOverrideEnv = "FAB_DISK_CUSHION"
	cushionLogTag      = "fab-disk-cushion"
	cushionEnabledKey  = "disk.cushion.enabled"
	cushionWarnKey     = "disk.cushion.warn_pct"
	cushionRefuseKey   = "disk.cushion.refuse_pct"
	cushionPathsKey    = "disk.cushion.paths"
	cushionWarnFreeKey = "disk.cushion.warn_min_free_gb"
	cushionRefuseFree  = "disk.cushion.refuse_min_free_gb"
	cushionFloorUnit   = int64(1) << 30
)

// cushionVolume is one filesystem the cushion read: the mount point that holds a path, its size and what an unprivileged
// writer can still put there (f_bavail), in bytes.
type cushionVolume struct {
	Mount       string
	Size, Avail int64
	Dev         uint64
}

func (v cushionVolume) usedPct() float64 {
	if v.Size <= 0 {
		return 0
	}
	return 100 * float64(v.Size-v.Avail) / float64(v.Size)
}

// statVolume reads the volume holding path: one stat and one statfs, then a stat per parent up to the mount point (the
// last directory on the same device). Never a walk of the volume's contents.
var statVolume = func(path string) (cushionVolume, error) {
	where, err := filepath.Abs(path)
	if err != nil {
		return cushionVolume{}, err
	}
	if real, err := filepath.EvalSymlinks(where); err == nil {
		where = real
	}
	var st syscall.Stat_t
	if err := syscall.Stat(where, &st); err != nil {
		return cushionVolume{}, &os.PathError{Op: "stat", Path: where, Err: err}
	}
	var fs syscall.Statfs_t
	if err := syscall.Statfs(where, &fs); err != nil {
		return cushionVolume{}, &os.PathError{Op: "statfs", Path: where, Err: err}
	}
	unit := statfsBlockUnit(&fs)
	mount := where
	for mount != "/" {
		var up syscall.Stat_t
		parent := filepath.Dir(mount)
		if syscall.Stat(parent, &up) != nil || uint64(up.Dev) != uint64(st.Dev) {
			break
		}
		mount = parent
	}
	return cushionVolume{Mount: mount, Size: int64(fs.Blocks) * unit, Avail: int64(fs.Bavail) * unit, Dev: uint64(st.Dev)}, nil
}

// cushionSettings is the fab settings reader the cushion asks: this release's catalog under the caller's fab home (the
// host's settings.json over the catalog default), the reader fab mirror ensure uses.
var cushionSettings = func() (*fabsettings.Reader, error) {
	tree, err := releaseTree()
	if err != nil {
		return nil, err
	}
	home, err := envhome.FabHome()
	if err != nil {
		return nil, err
	}
	return fabsettings.New(tree, home), nil
}

// cushionLog is where an override is recorded beyond stderr: the system log under cushionLogTag (journalctl -t
// fab-disk-cushion). Best effort: a host with no system log still has the stderr line.
var cushionLog = func(line string) {
	if w, err := syslog.New(syslog.LOG_WARNING|syslog.LOG_USER, cushionLogTag); err == nil {
		w.Warning(line)
		w.Close()
	}
}

// cushionPolicy: a volume is judged at a level only when BOTH hold, its used percent at or over the level's pct
// and its free space under the level's min_free_gb (GiB, as fab disk counts).
type cushionPolicy struct {
	enabled              bool
	warn, refuse         int64
	warnFree, refuseFree int64
	paths                []string
}

func readCushionPolicy() (cushionPolicy, error) {
	reader, err := cushionSettings()
	if err != nil {
		return cushionPolicy{}, err
	}
	values := map[string]any{}
	for _, key := range []string{cushionEnabledKey, cushionWarnKey, cushionRefuseKey, cushionWarnFreeKey, cushionRefuseFree,
		cushionPathsKey} {
		if values[key], err = reader.Setting(key, ""); err != nil {
			return cushionPolicy{}, err
		}
	}
	var pol cushionPolicy
	var ok bool
	if pol.enabled, ok = values[cushionEnabledKey].(bool); !ok {
		return cushionPolicy{}, fmt.Errorf("%s is not true or false: %v", cushionEnabledKey, values[cushionEnabledKey])
	}
	for key, into := range map[string]*int64{cushionWarnKey: &pol.warn, cushionRefuseKey: &pol.refuse,
		cushionWarnFreeKey: &pol.warnFree, cushionRefuseFree: &pol.refuseFree} {
		n, ok := values[key].(json.Number)
		if !ok {
			return cushionPolicy{}, fmt.Errorf("%s is not a whole number: %v", key, values[key])
		}
		if *into, err = n.Int64(); err != nil {
			return cushionPolicy{}, fmt.Errorf("%s is not a whole number: %v", key, n)
		}
	}
	words, ok := values[cushionPathsKey].([]any)
	if !ok {
		return cushionPolicy{}, fmt.Errorf("%s is not a list of paths: %v", cushionPathsKey, values[cushionPathsKey])
	}
	for _, word := range words {
		if text, ok := word.(string); ok && text != "" {
			pol.paths = append(pol.paths, text)
		}
	}
	return pol, nil
}

// cushionRoots are the client's own roots, disk.cushion.paths' default: its tmp root (TMPDIR, else /tmp: where the source
// snapshot, the ssh error file and the input stage are written) and its client root (--client-root, else FABD_CLIENT_ROOT).
func cushionRoots(clientRoot string) []string {
	roots := []string{os.TempDir()}
	if clientRoot == "" {
		clientRoot = os.Getenv("FABD_CLIENT_ROOT")
	}
	if clientRoot != "" {
		roots = append(roots, clientRoot)
	}
	return roots
}

// diskCushion judges the client's volumes before one new job: 0 lets it go on, any other value is the exit code of a
// refusal that has already been said. Nothing is shipped or submitted before it answers.
func diskCushion(clientRoot string) int {
	override := os.Getenv(cushionOverrideEnv)
	if override != "" && override != "off" {
		errf("disk cushion: %s=%q is not off, so the cushion stands", cushionOverrideEnv, override)
		override = ""
	}
	pol, err := readCushionPolicy()
	if err != nil {
		errf("disk cushion: its settings do not read (%v); not judged, the job goes on", err)
		return 0
	}
	if !pol.enabled {
		return 0
	}
	paths := pol.paths
	if len(paths) == 0 {
		paths = cushionRoots(clientRoot)
	}
	var order []uint64
	volumes := map[uint64]cushionVolume{}
	holds := map[uint64][]string{}
	for _, path := range paths {
		v, err := statVolume(path)
		if err != nil {
			errf("disk cushion: %s does not read (%v); not judged, the job goes on", path, err)
			continue
		}
		if _, seen := volumes[v.Dev]; !seen {
			order = append(order, v.Dev)
			volumes[v.Dev] = v
		}
		holds[v.Dev] = append(holds[v.Dev], path)
	}
	var refusals, judged []string
	for _, dev := range order {
		v := volumes[dev]
		pct := v.usedPct()
		head := fmt.Sprintf("%s (holds %s) is %.1f%% used, %s free", v.Mount, strings.Join(holds[dev], ", "), pct,
			sizeWords(v.Avail))
		switch {
		case pol.refuse < 100 && pct >= float64(pol.refuse) && float64(v.Avail) < float64(pol.refuseFree)*float64(cushionFloorUnit):
			line := fmt.Sprintf("disk cushion REFUSED this new job: %s, at or over %s %d and under %s %d", head,
				cushionRefuseKey, pol.refuse, cushionRefuseFree, pol.refuseFree)
			refusals = append(refusals, line)
			judged = append(judged, line)
		case pol.warn < 100 && pct >= float64(pol.warn) && float64(v.Avail) < float64(pol.warnFree)*float64(cushionFloorUnit):
			line := fmt.Sprintf("disk cushion: %s, at or over %s %d and under %s %d; new jobs are refused at %s %d "+
				"under %s %d", head, cushionWarnKey, pol.warn, cushionWarnFreeKey, pol.warnFree, cushionRefuseKey, pol.refuse,
				cushionRefuseFree, pol.refuseFree)
			judged = append(judged, line)
			errf("%s", line)
		default:
			judged = append(judged, fmt.Sprintf("disk cushion: %s, not at %s %d with under %s %d", head, cushionWarnKey,
				pol.warn, cushionWarnFreeKey, pol.warnFree))
		}
	}
	if override == "off" {
		said := "nothing at or over " + cushionRefuseKey
		if len(refusals) > 0 {
			said = strings.Join(refusals, "; ")
		}
		head := fmt.Sprintf("disk cushion OVERRIDDEN by %s=off for this call (pid %d, uid %d)", cushionOverrideEnv,
			os.Getpid(), os.Getuid())
		errf("%s: %s; the job goes on, and this override is in the system log (journalctl -t %s)", head, said, cushionLogTag)
		cushionLog(head + ": " + strings.Join(judged, " | "))
		return 0
	}
	if len(refusals) == 0 {
		return 0
	}
	for _, line := range refusals {
		errf("%s", line)
	}
	errf("disk cushion: nothing was shipped or submitted, and running jobs go on. Free space on that volume; or let this one "+
		"call through with %s=off (logged); or turn the cushion off for this host with 'fab settings set %s false --because "+
		"WHY', or raise %s", cushionOverrideEnv, cushionEnabledKey, cushionRefuseKey)
	return fabd.ExitRefused
}
