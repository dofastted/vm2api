package slotgate

import (
	"encoding/base64"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"strings"
	"syscall"
)

func codexField(fields map[string]any, key string) string {
	text, _ := fields[key].(string)
	return strings.TrimSpace(text)
}

// ABI 1 loads the first usable account for each inference. Read the same file
// after dialing the slot, without forwarding credentials over the tunnel.
func codexWorkspace(slot string) string {
	path := filepath.Join(slot, "codex-credentials.json")
	f, err := os.OpenFile(path, os.O_RDONLY|syscall.O_NOFOLLOW|syscall.O_NONBLOCK, 0)
	if err != nil {
		return ""
	}
	defer f.Close()
	if info, err := f.Stat(); err != nil || !info.Mode().IsRegular() {
		return ""
	}
	const limit = 1 << 20
	raw, err := io.ReadAll(io.LimitReader(f, limit+1))
	if err != nil || len(raw) > limit {
		return ""
	}
	// Use exact JSON keys, as in the Rust kernel (struct tags also match case variants).
	var file map[string]any
	if json.Unmarshal(raw, &file) != nil {
		return ""
	}
	accounts, _ := file["accounts"].([]any)
	for _, row := range accounts {
		account, _ := row.(map[string]any)
		access := codexField(account, "access_token")
		if access == "" {
			continue
		}
		if id := codexField(account, "chatgpt_account_id"); id != "" {
			return id
		}
		for _, token := range []string{codexField(account, "id_token"), access} {
			_, rest, _ := strings.Cut(token, ".")
			payload, _, _ := strings.Cut(rest, ".")
			payload = strings.ReplaceAll(strings.ReplaceAll(payload, "+", "-"), "/", "_")
			decoded, err := base64.RawURLEncoding.DecodeString(strings.TrimRight(payload, "="))
			var claims map[string]any
			if err != nil || json.Unmarshal(decoded, &claims) != nil {
				continue
			}
			auth, _ := claims["https://api.openai.com/auth"].(map[string]any)
			if id := codexField(auth, "chatgpt_account_id"); id != "" {
				return id
			}
		}
		return ""
	}
	return ""
}
