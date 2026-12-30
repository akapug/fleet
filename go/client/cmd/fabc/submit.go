package main

import "github.com/akapug/fleet/client/internal/fabd"

// submitRetrying submits job.submit, dropping optional hints an older fabd refuses (fabd.SubmitRetrying).
func submitRetrying(binding *fabd.Binding, fields map[string]any, key string) (map[string]any, error) {
	return fabd.SubmitRetrying(binding, fields, key)
}
