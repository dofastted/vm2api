package oauth

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"time"

	"github.com/dofastted/kin-gateway/worker/internal/credential"
)

// CodeOutcomeUnknown marks a refresh that reached the token endpoint without a usable
// answer. The refresh token may already be spent upstream, so it is never sent again.
const CodeOutcomeUnknown = "refresh_outcome_unknown"

// The journal lives next to the credential and outlives this process: a control-plane
// retry, a worker restart or a second caller all see that the last send with this exact
// refresh token never resolved. It names the token by digest only.
type attemptJournal struct {
	Token     string `json:"refresh_token_sha256"`
	AttemptID string `json:"attempt_id,omitempty"`
	StartedAt int64  `json:"started_at"`
}

func attemptJournalPath(store *credential.Store) string {
	return store.Path + ".refresh-attempt"
}

func tokenDigest(refreshToken string) string {
	sum := sha256.Sum256([]byte(refreshToken))
	return hex.EncodeToString(sum[:])
}

// pendingAttempt reports whether a send with this refresh token is unresolved. A journal
// for another token (rotated by the in-slot CLI or by re-authorization) is stale and removed.
func pendingAttempt(store *credential.Store, refreshToken string) (bool, error) {
	data, err := os.ReadFile(attemptJournalPath(store))
	if errors.Is(err, os.ErrNotExist) {
		return false, nil
	}
	if err != nil {
		return false, err
	}
	var journal attemptJournal
	if json.Unmarshal(data, &journal) != nil || journal.Token == "" {
		// Unreadable means a write was cut short: treat it as unresolved rather than guess.
		return true, nil
	}
	if journal.Token != tokenDigest(refreshToken) {
		return false, clearAttemptJournal(store)
	}
	return true, nil
}

func writeAttemptJournal(store *credential.Store, refreshToken, attemptID string) error {
	data, err := json.Marshal(attemptJournal{Token: tokenDigest(refreshToken), AttemptID: attemptID, StartedAt: time.Now().UnixMilli()})
	if err != nil {
		return err
	}
	path := attemptJournalPath(store)
	dir := filepath.Dir(path)
	if err = os.MkdirAll(dir, 0o700); err != nil {
		return err
	}
	tmp, err := os.CreateTemp(dir, filepath.Base(path)+".tmp-*")
	if err != nil {
		return err
	}
	tmpPath := tmp.Name()
	committed := false
	defer func() {
		if !committed {
			_ = os.Remove(tmpPath)
		}
	}()
	if err = tmp.Chmod(0o600); err != nil {
		_ = tmp.Close()
		return err
	}
	if _, err = tmp.Write(data); err == nil {
		err = tmp.Sync() // must be on disk before the request can leave
	}
	if closeErr := tmp.Close(); err == nil {
		err = closeErr
	}
	if err != nil {
		return err
	}
	if err = os.Rename(tmpPath, path); err != nil {
		return err
	}
	if dirFile, dirErr := os.Open(dir); dirErr == nil {
		_ = dirFile.Sync()
		_ = dirFile.Close()
	}
	committed = true
	return nil
}

func clearAttemptJournal(store *credential.Store) error {
	err := os.Remove(attemptJournalPath(store))
	if errors.Is(err, os.ErrNotExist) {
		return nil
	}
	return err
}
