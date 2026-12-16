package envhome

// os.path parity helpers. Python's posixpath is LEXICAL — it never cleans
// ".." the way filepath.Clean does — so the joins below are hand-rolled
// rather than delegated to path/filepath, which would silently rewrite
// resolved roots (the byte-for-byte parity the platform map's differential
// test demands). Every helper's expected values are measured against
// CPython, not assumed.

import (
	"errors"
	"os"
	"os/user"
	"strings"
)

// join mirrors posixpath.join (what os.path.join calls) line for line:
// a component starting with "/" discards everything before it; otherwise
// the separator is added unless the path is empty or already ends in
// one — so a TRAILING "" component leaves a trailing "/" ('a/' ), exactly
// as Python does. Result is NOT normalized — ".." and "." ride through
// untouched, and "a//" + "b" stays "a//b".
func join(elem ...string) string {
	if len(elem) == 0 {
		return ""
	}
	path := elem[0]
	for _, b := range elem[1:] {
		if strings.HasPrefix(b, "/") {
			path = b
		} else if path == "" || strings.HasSuffix(path, "/") {
			path += b
		} else {
			path += "/" + b
		}
	}
	return path
}

// abspath mirrors posixpath.abspath: normpath(join(os.getcwd(), path)) for
// a relative path, normpath(path) for an absolute one.
func abspath(path string) (string, error) {
	if !strings.HasPrefix(path, "/") {
		cwd, err := os.Getwd()
		if err != nil {
			return "", err
		}
		path = join(cwd, path)
	}
	return normpath(path), nil
}

// ExpandUser is posixpath.expanduser over the process environment.
func ExpandUser(path string) string { return expandUser(path, processEnviron()) }

// Abspath is posixpath.abspath: the lexical absolute path, never a symlink resolved.
func Abspath(path string) (string, error) { return abspath(path) }

// expandUser mirrors posixpath.expanduser (CPython 3.14 posixpath.py:229-281)
// for the "~" forms the client needs: a leading "~" expands through the
// environment's HOME (a sandbox that sets HOME reads its own tree — and
// 'HOME' not in os.environ is a PRESENCE test, so HOME="" still counts);
// "~user" consults the account database via os/user and stays literal when
// the lookup fails, as Python's pwd.getpwnam KeyError arm does. The two
// tails that are easy to miss, both ported verbatim:
//
//   - userhome is rstrip("/")'d before the concat, so HOME="/h/" expands
//     "~/x" to "/h/x", never "/h//x";
//   - the result is `(userhome + path[i:]) or sep` — an empty sum answers
//     "/", so expanduser("~") with HOME="" is "/", NOT "".
//
// A path not starting with "~" is returned unchanged.
func expandUser(path string, env map[string]string) string {
	if path == "" || path[0] != '~' {
		return path
	}
	i := strings.IndexByte(path, '/')
	if i < 0 {
		i = len(path)
	}
	var userhome string
	if i == 1 {
		// "~" or "~/...": os.environ['HOME'] when present, else the
		// account database (pwd.getpwuid ~ user.Current), literal on
		// failure.
		if h, ok := env["HOME"]; ok {
			userhome = h
		} else if u, err := user.Current(); err == nil {
			userhome = u.HomeDir
		} else {
			return path
		}
	} else {
		// "~user...": pwd.getpwnam ~ user.Lookup; failure keeps the
		// literal, as Python's KeyError arm does. An empty pw_dir is NOT
		// filtered — "(userhome + path[i:]) or sep" decides, as Python's.
		u, err := user.Lookup(path[1:i])
		if err != nil {
			return path
		}
		userhome = u.HomeDir
	}
	userhome = strings.TrimRight(userhome, "/")
	if out := userhome + path[i:]; out != "" {
		return out
	}
	return "/"
}

// normpath mirrors posixpath.normpath exactly (verified against CPython):
// collapse redundant slashes, resolve "." and ".." lexically, preserve a
// leading "//" (exactly two slashes keep their meaning; three or more
// collapse to one), and NEVER preserve a trailing slash — "/a/b/" is
// "/a/b", "a/." is "a", "a/.." is ".". ".." at the root is dropped; a
// relative path that normalizes to nothing answers ".".
func normpath(path string) string {
	if path == "" {
		return "."
	}
	// Count leading slashes; exactly "//" is preserved, ">2" collapses.
	i := 0
	for i < len(path) && path[i] == '/' {
		i++
	}
	var initial string
	switch {
	case i == 1:
		initial = "/"
	case i == 2:
		initial = "//"
	case i > 2:
		initial = "/"
	}
	parts := strings.Split(path[i:], "/")
	out := make([]string, 0, len(parts))
	for _, p := range parts {
		switch p {
		case "", ".":
			continue
		case "..":
			if len(out) > 0 && out[len(out)-1] != ".." {
				out = out[:len(out)-1]
			} else if initial == "" {
				out = append(out, "..")
			}
			// at root ("/" or "//") a ".." is dropped, as Python does
		default:
			out = append(out, p)
		}
	}
	joined := strings.Join(out, "/")
	if initial != "" {
		if joined == "" {
			return initial
		}
		return initial + joined
	}
	if joined == "" {
		return "."
	}
	return joined
}

// realpath mirrors posixpath.realpath(path, strict=False) — a literal port
// of CPython 3.14's posixpath.py:388-508 (_joinrealpath, non-strict):
// lstat per component, symlinks spliced back onto an explicit part stack
// with marker frames, "." / ".." resolved against the RESOLVED path (not
// lexically — "/link/.." answers the link target's parent), a missing tail
// never fails, and every lstat/readlink OSError ignored (the component
// stays literal). A relative path is made absolute against the cwd first;
// os.Getwd may return a $PWD spelling but every component still runs
// through this resolver, so the answer is the same fully-resolved one
// Python's physical getcwd starts from.
//
// LOOP LAW (posixpath.py:464-483, strict=False): `seen` maps a link path
// to its FULLY RESOLVED target once known — a revisit jumps straight to
// the cached target — while a revisit while still unresolved is a loop
// and the link name stays LITERAL in the answer (never an error, never a
// hang). The marker frames below are CPython's rest.append(newpath);
// rest.append(None) pair: when the marker pops, the resolved target is
// recorded for the link path popped beside it.
func realpath(path string) (string, error) {
	if !strings.HasPrefix(path, "/") {
		cwd, err := os.Getwd()
		if err != nil {
			return "", err
		}
		path = join(cwd, path)
	}
	// rest is CPython's filename.split(sep)[::-1]: a stack popped from the
	// end. rpMark stands in for the None marker — NUL cannot appear in a
	// path component, so it can never collide with real input.
	const rpMark = "\x00"
	rest := strings.Split(path, "/")
	for i, j := 0, len(rest)-1; i < j; i, j = i+1, j-1 {
		rest[i], rest[j] = rest[j], rest[i]
	}
	partCount := len(rest)
	rp := "/"                              // the resolved path; always absolute here
	resolved := make(map[string]string, 8) // link path -> resolved target
	open := make(map[string]bool, 8)       // link paths mid-resolution
	for partCount > 0 {
		name := rest[len(rest)-1]
		rest = rest[:len(rest)-1]
		if name == rpMark {
			// Resolved symlink target: record it for the link path that
			// sits beneath the marker (CPython's `seen[rest.pop()] = path`).
			linkpath := rest[len(rest)-1]
			rest = rest[:len(rest)-1]
			resolved[linkpath] = rp
			delete(open, linkpath)
			continue
		}
		partCount--
		if name == "" || name == "." {
			continue
		}
		if name == ".." {
			// path[:path.rindex(sep)] or sep — pop the last resolved
			// component; ".." at the root stays at the root.
			if i := strings.LastIndex(rp, "/"); i > 0 {
				rp = rp[:i]
			} else {
				rp = "/"
			}
			continue
		}
		var newpath string
		if rp == "/" {
			newpath = rp + name
		} else {
			newpath = rp + "/" + name
		}
		st, err := os.Lstat(newpath)
		if err != nil || st.Mode()&os.ModeSymlink == 0 {
			// Not a link (or lstat failed — non-strict ignores it):
			// the component is literal, missing tail included.
			rp = newpath
			continue
		}
		if tgt, ok := resolved[newpath]; ok {
			rp = tgt // cached resolved target (posixpath.py:472-477)
			continue
		}
		if open[newpath] {
			rp = newpath // loop: the link stays literal (posixpath.py:478-483)
			continue
		}
		target, err := os.Readlink(newpath)
		if err != nil {
			rp = newpath // ignored_error arm
			continue
		}
		// Resolve the symbolic link: an absolute target re-roots rp at
		// "/"; either way the target's own parts go back on the stack
		// UNDER the (link path, marker) pair, so they resolve first and
		// the marker records the answer for next time.
		if strings.HasPrefix(target, "/") {
			rp = "/"
		}
		open[newpath] = true
		rest = append(rest, newpath, rpMark)
		parts := strings.Split(target, "/")
		for i, j := 0, len(parts)-1; i < j; i, j = i+1, j-1 {
			parts[i], parts[j] = parts[j], parts[i]
		}
		rest = append(rest, parts...)
		partCount += len(parts)
	}
	return rp, nil
}

// defaultSurface mirrors the READ side of home.py:900-915
// default_surface(): the DEFAULT arm's answer. On a host with /dev/shm
// the default stands; without it Python would establish a RAM root —
// category C, which the client never does — so this returns an error
// rather than silently answering the wrong surface. readonly=True in
// Python raises the same way ("read-only resolution unavailable").
func defaultSurface(path string, readonly bool) (string, error) {
	if strings.HasPrefix(path, "/dev/shm") {
		if st, err := os.Stat("/dev/shm"); err != nil || !st.IsDir() {
			if readonly {
				return "", errors.New("default RAM surface requires establishment; read-only resolution unavailable")
			}
			return "", errors.New("default RAM surface requires establishment; the client never establishes (home.py ram_root is category C)")
		}
	}
	return path, nil
}
