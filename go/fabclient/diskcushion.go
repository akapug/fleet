package fabclient

import (
	"encoding/json"
	"fmt"
	"log/syslog"
	"math"
	"os"
	"path/filepath"
	"strings"
	"syscall"
)

const (
	cushionEnabledKey = "disk.cushion.enabled"
	cushionWarnKey    = "disk.cushion.warn_pct"
	cushionRefuseKey  = "disk.cushion.refuse_pct"
	cushionWarnFree   = "disk.cushion.warn_min_free_gb"
	cushionRefuseFree = "disk.cushion.refuse_min_free_gb"
	cushionPathsKey   = "disk.cushion.paths"
	cushionOverride   = "FAB_DISK_CUSHION"
	cushionLogTag     = "fab-disk-cushion"
	cushionFloorUnit  = 1 << 30
)

type diskCushionPolicy struct {
	enabled              bool
	warn, refuse         int64
	warnFree, refuseFree int64
	paths                []string
}

func readDiskCushion() (diskCushionPolicy, error) {
	home, err := FabHome()
	if err != nil {
		return diskCushionPolicy{}, err
	}
	reader := newRouteSettings("", home)
	var p diskCushionPolicy
	enabled, err := reader.Setting(cushionEnabledKey, "")
	if err != nil {
		return p, err
	}
	p.enabled = enabled.(bool)
	paths, err := reader.Setting(cushionPathsKey, "")
	if err != nil {
		return p, err
	}
	for _, path := range paths.([]any) {
		p.paths = append(p.paths, path.(string))
	}
	for _, setting := range []struct {
		key string
		out *int64
	}{{cushionWarnKey, &p.warn}, {cushionRefuseKey, &p.refuse}, {cushionWarnFree, &p.warnFree}, {cushionRefuseFree, &p.refuseFree}} {
		val, err := reader.Setting(setting.key, "")
		if err != nil {
			return p, err
		}
		if *setting.out, err = val.(json.Number).Int64(); err != nil {
			return p, fmt.Errorf("%s: %w", setting.key, err)
		}
	}
	return p, nil
}

// The bounds Sending weighs a folder's untracked files by (untracked.go).
const (
	looseWarnKey = "fab.loose_files_warn_mb"
	looseMaxKey  = "fab.loose_files_max_mb"
)

// LooseLimits reads both bounds, in MiB, from the settings the disk cushion reads; 0 is off.
func LooseLimits() (warnMB, maxMB int64, err error) {
	home, err := FabHome()
	if err != nil {
		return 0, 0, err
	}
	reader := newRouteSettings("", home)
	for key, into := range map[string]*int64{looseWarnKey: &warnMB, looseMaxKey: &maxMB} {
		value, err := reader.Setting(key, "")
		if err != nil {
			return 0, 0, err
		}
		if *into, err = value.(json.Number).Int64(); err != nil {
			return 0, 0, fmt.Errorf("%s: %w", key, err)
		}
	}
	return warnMB, maxMB, nil
}

// A filesystem's size and space available to an unprivileged writer (f_bavail).
func diskBytes(path string) (size, free int64, err error) {
	var st syscall.Statfs_t
	if err := syscall.Statfs(path, &st); err != nil {
		return 0, 0, &os.PathError{Op: "statfs", Path: path, Err: err}
	}
	unit := fragmentSize(&st)
	if unit <= 0 {
		unit = int64(st.Bsize)
	}
	if unit <= 0 {
		return 0, 0, fmt.Errorf("statfs %s returned no block size", path)
	}
	bytes := func(blocks uint64) int64 {
		if blocks > uint64(math.MaxInt64/unit) {
			return math.MaxInt64
		}
		return int64(blocks) * unit
	}
	return bytes(st.Blocks), bytes(st.Bavail), nil
}

func sizeWords(n int64) string {
	if n >= cushionFloorUnit {
		return fmt.Sprintf("%.2f GiB", float64(n)/cushionFloorUnit)
	}
	return fmt.Sprintf("%.1f MiB", float64(n)/(1<<20))
}

type cushionVolume struct {
	mount      string
	size, free int64
	device     uint64
}

var statCushionVolume = func(path string) (cushionVolume, error) {
	where, err := filepath.EvalSymlinks(path)
	if err != nil {
		return cushionVolume{}, err
	}
	where, err = filepath.Abs(where)
	if err != nil {
		return cushionVolume{}, err
	}
	var st syscall.Stat_t
	if err := syscall.Stat(where, &st); err != nil {
		return cushionVolume{}, err
	}
	size, free, err := diskBytes(where)
	if err != nil {
		return cushionVolume{}, err
	}
	mount := where
	for parent := filepath.Dir(mount); parent != mount; parent = filepath.Dir(mount) {
		var up syscall.Stat_t
		if syscall.Stat(parent, &up) != nil || up.Dev != st.Dev {
			break
		}
		mount = parent
	}
	return cushionVolume{mount, size, free, uint64(st.Dev)}, nil
}

var logDiskOverride = func(line string) {
	if w, err := syslog.New(syslog.LOG_WARNING|syslog.LOG_USER, cushionLogTag); err == nil {
		defer w.Close()
		_ = w.Warning(line)
	}
}

func CheckSubmitDisk(clientRoot string) int {
	override := os.Getenv(cushionOverride)
	if override != "" && override != "off" {
		errLine("disk cushion: %s=%q is not off, so the cushion stands", cushionOverride, override)
	}
	p, err := readDiskCushion()
	if err != nil {
		errLine("disk cushion: its settings do not read (%v); not judged, the job goes on", err)
		return 0
	}
	if !p.enabled {
		return 0
	}
	paths := p.paths
	if len(paths) == 0 {
		paths = []string{os.TempDir()}
		if root := firstNonEmpty(clientRoot, os.Getenv("FABD_CLIENT_ROOT")); root != "" {
			paths = append(paths, ExpandUser(root))
		}
	}
	type reading struct {
		cushionVolume
		paths []string
	}
	var volumes []*reading
	byDevice := map[uint64]*reading{}
	for _, path := range paths {
		v, err := statCushionVolume(path)
		if err != nil {
			errLine("disk cushion: %s does not read (%v); not judged, the job goes on", path, err)
			continue
		}
		r := byDevice[v.device]
		if r == nil {
			r = &reading{cushionVolume: v}
			byDevice[v.device] = r
			volumes = append(volumes, r)
		}
		r.paths = append(r.paths, path)
	}
	var refused bool
	var judged []string
	for _, v := range volumes {
		pct := 0.0
		if v.size > 0 {
			pct = 100 * float64(v.size-v.free) / float64(v.size)
		}
		head := fmt.Sprintf("%s (holds %s) is %.1f%% used, %s free", v.mount, strings.Join(v.paths, ", "), pct, sizeWords(v.free))
		at := func(used, free int64) bool {
			return used < 100 && pct >= float64(used) && float64(v.free) < float64(free)*cushionFloorUnit
		}
		line := ""
		switch {
		case at(p.refuse, p.refuseFree):
			refused = true
			line = fmt.Sprintf("disk cushion REFUSED this new job: %s, at or over %s %d and under %s %d", head,
				cushionRefuseKey, p.refuse, cushionRefuseFree, p.refuseFree)
			if override != "off" {
				errLine("%s", line)
			}
		case at(p.warn, p.warnFree):
			line = fmt.Sprintf("disk cushion: %s, at or over %s %d and under %s %d; new jobs are refused at %s %d and under %s %d",
				head, cushionWarnKey, p.warn, cushionWarnFree, p.warnFree, cushionRefuseKey, p.refuse, cushionRefuseFree, p.refuseFree)
			errLine("%s", line)
		default:
			line = "disk cushion: " + head
		}
		judged = append(judged, line)
	}
	if override == "off" {
		outcome := "nothing at the refusal threshold"
		if refused {
			outcome = "this job would have been refused"
		}
		head := fmt.Sprintf("disk cushion OVERRIDDEN by %s=off for this call (pid %d, uid %d)", cushionOverride, os.Getpid(), os.Getuid())
		errLine("%s: %s; the job goes on, and this override is in the system log (journalctl -t %s)", head, outcome, cushionLogTag)
		logDiskOverride(head + ": " + strings.Join(judged, " | "))
		return 0
	}
	if refused {
		errLine("disk cushion: nothing was shipped or submitted, and running jobs go on. Free space there, or let this one call through with %s=off (logged)", cushionOverride)
		return ExitRefused
	}
	return 0
}
