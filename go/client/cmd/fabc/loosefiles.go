package main

import (
	"encoding/json"
	"fmt"
)

// looseLimits reads fab.loose_files_warn_mb and fab.loose_files_max_mb, the bounds fabd.Sending weighs a folder's
// untracked files by, from the settings the disk cushion reads.
func looseLimits() (warnMB, maxMB int64, err error) {
	reader, err := cushionSettings()
	if err != nil {
		return 0, 0, err
	}
	for key, into := range map[string]*int64{"fab.loose_files_warn_mb": &warnMB, "fab.loose_files_max_mb": &maxMB} {
		value, err := reader.Setting(key, "")
		if err != nil {
			return 0, 0, err
		}
		n, ok := value.(json.Number)
		if !ok {
			return 0, 0, fmt.Errorf("%s is not a whole number: %v", key, value)
		}
		if *into, err = n.Int64(); err != nil {
			return 0, 0, fmt.Errorf("%s is not a whole number: %v", key, n)
		}
	}
	return warnMB, maxMB, nil
}
