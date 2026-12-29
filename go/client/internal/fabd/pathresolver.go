package fabd

import (
	"os"
	"path/filepath"
)

// PathResolver memoizes RealPath across directory prefixes so resolving many sibling paths
// (such as every entry in registry.json) stats each shared ancestor once instead of once per path.
type PathResolver struct {
	cache map[string]cachedRealPath
}

type cachedRealPath struct {
	path   string
	exists bool
}

func NewPathResolver() *PathResolver {
	return &PathResolver{cache: map[string]cachedRealPath{}}
}

func (r *PathResolver) Real(path string) string {
	abs, err := filepath.Abs(path)
	if err != nil {
		return path
	}
	return r.eval(filepath.Clean(abs)).path
}

func (r *PathResolver) eval(clean string) cachedRealPath {
	if got, ok := r.cache[clean]; ok {
		return got
	}
	parent := filepath.Dir(clean)
	if parent == clean {
		res := cachedRealPath{path: clean, exists: true}
		r.cache[clean] = res
		return res
	}
	rp := r.eval(parent)
	if !rp.exists {
		res := cachedRealPath{path: clean, exists: false}
		r.cache[clean] = res
		return res
	}
	joined := filepath.Join(rp.path, filepath.Base(clean))
	info, err := os.Lstat(joined)
	if err != nil {
		res := cachedRealPath{path: clean, exists: false}
		r.cache[clean] = res
		return res
	}
	if info.Mode()&os.ModeSymlink == 0 {
		res := cachedRealPath{path: joined, exists: true}
		r.cache[clean] = res
		return res
	}
	resolved, err := filepath.EvalSymlinks(joined)
	if err != nil {
		res := cachedRealPath{path: clean, exists: false}
		r.cache[clean] = res
		return res
	}
	res := cachedRealPath{path: resolved, exists: true}
	r.cache[clean] = res
	return res
}
