package server

import (
	"bytes"
	"encoding/json"
	"io"
	"net/http"
	"net/http/httptest"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"testing"
)

func key32() []byte {
	k := make([]byte, 32)
	for i := range k {
		k[i] = byte(i + 3)
	}
	return k
}

func call(t *testing.T, h http.Handler, method, path, cap, principal string, policy Policy, body string) (int, string) {
	t.Helper()
	raw, _ := json.Marshal(policy)
	req := httptest.NewRequest(method, path, strings.NewReader(body))
	req.Header.Set("X-Kin-Redact-Capability", cap)
	req.Header.Set("X-Kin-Redact-Principal", principal)
	req.Header.Set("X-Kin-Redact-Session", "sess")
	req.Header.Set("X-Kin-Redact-Policy", string(raw))
	res := httptest.NewRecorder()
	h.ServeHTTP(res, req)
	out, _ := io.ReadAll(res.Body)
	return res.Code, string(out)
}

func TestMaskRestoreIsolatesPrincipals(t *testing.T) {
	s := New("cap-1", key32())
	h := s.Handler()
	policy := Policy{Secrets: true}
	secret := "sk-" + "proj-" + "Aa1Bb2Cc3Dd4Ee5Ff6Gg"
	code, masked := call(t, h, "POST", "/v1/mask", "cap-1", "key-a", policy, "token "+secret)
	if code != 200 || strings.Contains(masked, secret) || !strings.Contains(masked, "{{R_API_KEY_") {
		t.Fatalf("mask %d %q", code, masked)
	}
	code, restored := call(t, h, "POST", "/v1/restore", "cap-1", "key-a", policy, masked)
	if code != 200 || !strings.Contains(restored, secret) {
		t.Fatalf("restore %d %q", code, restored)
	}
	code, other := call(t, h, "POST", "/v1/restore", "cap-1", "key-b", policy, masked)
	if code != 200 || strings.Contains(other, secret) {
		t.Fatalf("cross restore %d %q", code, other)
	}
	code, _ = call(t, h, "GET", "/health", "nope", "key-a", policy, "")
	if code != 401 {
		t.Fatalf("health auth %d", code)
	}
	req := httptest.NewRequest("GET", "/health", nil)
	req.Header.Set("X-Kin-Redact-Capability", "cap-1")
	res := httptest.NewRecorder()
	h.ServeHTTP(res, req)
	if res.Code != 200 || !bytes.Contains(res.Body.Bytes(), []byte(`"tag_format":"R_v1"`)) {
		t.Fatalf("health %d %s", res.Code, res.Body.Bytes())
	}
}

func TestWordsAnyCaseMasksOtherCapitals(t *testing.T) {
	s := New("cap-1", key32())
	h := s.Handler()
	folded := Policy{Words: []string{"Nightjar"}, WordsAnyCase: true}
	code, masked := call(t, h, "POST", "/v1/mask", "cap-1", "key-a", folded, "plan NIGHTJAR")
	if code != 200 || strings.Contains(masked, "NIGHTJAR") {
		t.Fatalf("folded %d %q", code, masked)
	}
	exact := Policy{Words: []string{"Nightjar"}}
	code, plain := call(t, h, "POST", "/v1/mask", "cap-1", "key-b", exact, "plan NIGHTJAR")
	if code != 200 || !strings.Contains(plain, "NIGHTJAR") {
		t.Fatalf("exact %d %q", code, plain)
	}
}

func TestTransformBodyLimit(t *testing.T) {
	for _, path := range []string{"/v1/mask", "/v1/restore"} {
		for _, knownLength := range []bool{true, false} {
			for _, size := range []int{63, 64, 65} {
				t.Run(path+"/"+strconv.FormatBool(knownLength)+"/"+strconv.Itoa(size), func(t *testing.T) {
					s := New("cap-1", key32())
					body := `{"data":"` + strings.Repeat("x", size-11) + `"}`
					req := httptest.NewRequest("POST", path, strings.NewReader(body))
					if !knownLength {
						req.ContentLength = -1
					}
					req.Header.Set("X-Kin-Redact-Capability", "cap-1")
					req.Header.Set("X-Kin-Redact-Principal", "key-a")
					req.Header.Set("X-Kin-Redact-Policy", `{"secrets":true}`)
					req.Header.Set("X-Kin-Redact-Max-Body-Bytes", "64")
					res := httptest.NewRecorder()
					s.Handler().ServeHTTP(res, req)
					if size <= 64 {
						if res.Code != http.StatusOK || res.Body.String() != body {
							t.Fatalf("body not preserved: status=%d bytes=%d", res.Code, res.Body.Len())
						}
						return
					}
					var fault struct {
						Error struct {
							Code    string `json:"code"`
							Details struct {
								Retryable *bool `json:"retryable"`
							} `json:"details"`
						} `json:"error"`
					}
					if res.Code != http.StatusRequestEntityTooLarge || json.Unmarshal(res.Body.Bytes(), &fault) != nil ||
						fault.Error.Code != "redaction_body_too_large" || fault.Error.Details.Retryable == nil || *fault.Error.Details.Retryable {
						t.Fatalf("expected non-retryable 413, got %d %s", res.Code, res.Body.String())
					}
					if len(s.scopes) != 0 {
						t.Fatal("oversized body must be rejected before creating a scope")
					}
				})
			}
		}
	}
}

func TestTransformDefaultBodyLimit(t *testing.T) {
	code, body := call(t, New("cap-1", key32()).Handler(), "POST", "/v1/mask", "cap-1", "key-a",
		Policy{Secrets: true}, strings.Repeat("x", int(DefaultMaxBodyBytes)+1))
	if code != http.StatusRequestEntityTooLarge || !strings.Contains(body, `"redaction_body_too_large"`) {
		t.Fatalf("default limit must reject instead of truncating: %d", code)
	}
}

func TestTransformRejectsInvalidBodyLimit(t *testing.T) {
	for _, raw := range []string{"0", "-1", "NaN", "1.5", "9223372036854775808"} {
		req := httptest.NewRequest("POST", "/v1/mask", strings.NewReader("{}"))
		req.Header.Set("X-Kin-Redact-Capability", "cap-1")
		req.Header.Set("X-Kin-Redact-Principal", "key-a")
		req.Header.Set("X-Kin-Redact-Policy", `{"secrets":true}`)
		req.Header.Set("X-Kin-Redact-Max-Body-Bytes", raw)
		res := httptest.NewRecorder()
		New("cap-1", key32()).Handler().ServeHTTP(res, req)
		if res.Code != http.StatusBadRequest {
			t.Fatalf("limit %q: expected 400, got %d", raw, res.Code)
		}
	}
}

func TestConcurrentMaskRestoreAndEmptyCapability(t *testing.T) {
	// Empty capability server must always reject.
	emptySrv := New("", key32()).Handler()
	if code, _ := call(t, emptySrv, "GET", "/health", "", "key-a", Policy{Secrets: true}, ""); code != http.StatusUnauthorized {
		t.Fatalf("empty capability expected 401, got %d", code)
	}

	s := New("cap-race", key32())
	h := s.Handler()
	policy := Policy{Secrets: true}
	secret := "sk-" + "proj-" + "Aa1Bb2Cc3Dd4Ee5Ff6Gg"
	var wg sync.WaitGroup
	for i := 0; i < 8; i++ {
		wg.Add(1)
		go func(id int) {
			defer wg.Done()
			principal := "key-" + strconv.Itoa(id)
			code, masked := call(t, h, "POST", "/v1/mask", "cap-race", principal, policy, "token "+secret)
			if code != http.StatusOK || strings.Contains(masked, secret) {
				t.Errorf("mask %s failed: %d %q", principal, code, masked)
				return
			}
			code, restored := call(t, h, "POST", "/v1/restore", "cap-race", principal, policy, masked)
			if code != http.StatusOK || !strings.Contains(restored, secret) {
				t.Errorf("restore %s failed: %d %q", principal, code, restored)
			}
		}(i)
	}
	wg.Wait()
}

func TestLoadOrCreateKeyConcurrentSingleWinner(t *testing.T) {
	keyPath := filepath.Join(t.TempDir(), "nested", "redact.key")
	const workers = 24
	results := make([][]byte, workers)
	errs := make([]error, workers)
	start := make(chan struct{})
	var wg sync.WaitGroup
	for i := range workers {
		wg.Add(1)
		go func() {
			defer wg.Done()
			<-start
			results[i], errs[i] = LoadOrCreateKey(keyPath)
		}()
	}
	close(start)
	wg.Wait()

	for i := range workers {
		if errs[i] != nil {
			t.Fatalf("worker %d LoadOrCreateKey error: %v", i, errs[i])
		}
		if len(results[i]) != 32 {
			t.Fatalf("worker %d key length %d, want 32", i, len(results[i]))
		}
		if !bytes.Equal(results[i], results[0]) {
			t.Fatalf("worker %d got divergent deployment key", i)
		}
	}

	badPath := filepath.Join(t.TempDir(), "short.key")
	if err := os.WriteFile(badPath, []byte("short"), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := LoadOrCreateKey(badPath); err == nil {
		t.Fatal("expected short key file to fail")
	}
}
