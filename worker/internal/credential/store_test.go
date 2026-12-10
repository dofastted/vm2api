package credential

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

func TestStorePreservesUnknownFieldsAndRotatesGeneration(t *testing.T) {
	path := filepath.Join(t.TempDir(), "credentials.json")
	seed := map[string]any{
		"unknownTop": "keep",
		"claudeAiOauth": map[string]any{
			"accessToken":   "old-access",
			"refreshToken":  "old-refresh",
			"expiresAt":     time.Now().Add(time.Hour).UnixMilli(),
			"unknownOAuth":  "keep-too",
			"kinGeneration": float64(10),
		},
	}
	data, _ := json.Marshal(seed)
	if err := os.WriteFile(path, data, 0o600); err != nil {
		t.Fatal(err)
	}
	store := NewStore(path)
	current, document, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	current.AccessToken = "new-access"
	current.RefreshToken = "new-refresh"
	saved, err := store.Save(current, document)
	if err != nil {
		t.Fatal(err)
	}
	if saved.Generation <= 10 {
		t.Fatalf("generation = %d, want > 10", saved.Generation)
	}
	_, decoded, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	if decoded["unknownTop"] != "keep" {
		t.Fatalf("unknown top-level field was lost: %#v", decoded)
	}
	oauth := decoded["claudeAiOauth"].(map[string]any)
	if oauth["unknownOAuth"] != "keep-too" {
		t.Fatalf("unknown OAuth field was lost: %#v", oauth)
	}
	info, err := os.Stat(path)
	if err != nil {
		t.Fatal(err)
	}
	if info.Mode().Perm() != 0o600 {
		t.Fatalf("credential mode = %o, want 600", info.Mode().Perm())
	}
}

func TestStoreLockSerializesWriters(t *testing.T) {
	path := filepath.Join(t.TempDir(), "credentials.json")
	if err := os.WriteFile(path, []byte(`{"claudeAiOauth":{"accessToken":"a","refreshToken":"r","expiresAt":1}}`), 0o600); err != nil {
		t.Fatal(err)
	}
	store := NewStore(path)
	var (
		mu      sync.Mutex
		active  int
		maxSeen int
	)
	run := func() error {
		return store.WithLock(context.Background(), func() error {
			mu.Lock()
			active++
			if active > maxSeen {
				maxSeen = active
			}
			mu.Unlock()
			time.Sleep(20 * time.Millisecond)
			mu.Lock()
			active--
			mu.Unlock()
			return nil
		})
	}
	var wg sync.WaitGroup
	for i := 0; i < 5; i++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			if err := run(); err != nil {
				t.Errorf("WithLock: %v", err)
			}
		}()
	}
	wg.Wait()
	if maxSeen != 1 {
		t.Fatalf("max concurrent lock holders = %d, want 1", maxSeen)
	}
}

func TestAPIKeyNeverNeedsRefresh(t *testing.T) {
	cred := Credential{Type: TypeAPIKey, APIKey: "sk-ant-api03-test"}
	if !cred.Valid() {
		t.Fatal("api key should be valid")
	}
	if cred.NeedsRefresh(time.Now(), time.Hour) {
		t.Fatal("api key must not refresh")
	}
}

func TestSetupTokenWithoutRefreshNeverNeedsRefresh(t *testing.T) {
	cred := Credential{Type: TypeOfficialSetupToken, AccessToken: "sk-ant-oat01-live"}
	if cred.NeedsRefresh(time.Now(), time.Hour) {
		t.Fatal("official setup-token without refresh must not refresh")
	}
	cred.ExpiresAt = time.Now().Add(24 * time.Hour).UnixMilli()
	if cred.NeedsRefresh(time.Now(), time.Hour) {
		t.Fatal("unexpired setup-token must not refresh")
	}
}

func TestSaveSetupTokenClearsRefresh(t *testing.T) {
	path := filepath.Join(t.TempDir(), "credentials.json")
	if err := os.WriteFile(path, []byte(`{"type":"oauth","claudeAiOauth":{"accessToken":"old","refreshToken":"old-rt","expiresAt":1}}`), 0o600); err != nil {
		t.Fatal(err)
	}
	store := NewStore(path)
	current, document, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	current.Type = TypeOfficialSetupToken
	current.AccessToken = "sk-ant-oat01-setup"
	current.RefreshToken = ""
	current.ExpiresAt = time.Now().Add(365 * 24 * time.Hour).UnixMilli()
	current.Scopes = []string{"user:inference"}
	saved, err := store.Save(current, document)
	if err != nil {
		t.Fatal(err)
	}
	if saved.RefreshToken != "" {
		t.Fatalf("saved refresh = %q, want empty", saved.RefreshToken)
	}
	loaded, document, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	if loaded.Type != TypeOfficialSetupToken || loaded.RefreshToken != "" {
		t.Fatalf("loaded = %#v", loaded)
	}
	oauth := nestedMap(document, "claudeAiOauth")
	if _, ok := oauth["refreshToken"]; ok {
		t.Fatalf("refreshToken should be deleted: %#v", oauth)
	}
}

func TestFullScopeSetupTokenLabelPreservesExplicitType(t *testing.T) {
	path := filepath.Join(t.TempDir(), "credentials.json")
	seed := `{"type":"setup-token","claudeAiOauth":{"accessToken":"full","refreshToken":"refresh","scopes":["user:profile","user:inference","user:sessions:claude_code"]}}`
	if err := os.WriteFile(path, []byte(seed), 0o600); err != nil {
		t.Fatal(err)
	}
	loaded, _, err := NewStore(path).Load()
	if err != nil {
		t.Fatal(err)
	}
	if loaded.Type != TypeSetupToken || loaded.RefreshToken != "refresh" {
		t.Fatalf("loaded = %#v, want setup-token with refresh", loaded)
	}
}

func TestStoreRoundTripAPIKey(t *testing.T) {
	path := filepath.Join(t.TempDir(), "credentials.json")
	store := NewStore(path)
	saved, err := store.Save(Credential{
		Type:    TypeAPIKey,
		APIKey:  "sk-ant-api03-live",
		BaseURL: "https://api.anthropic.com",
	}, nil)
	if err != nil {
		t.Fatal(err)
	}
	if !saved.IsAPIKey() || saved.Token() != "sk-ant-api03-live" {
		t.Fatalf("saved = %#v", saved)
	}
	loaded, document, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	if !loaded.IsAPIKey() || loaded.Token() != "sk-ant-api03-live" {
		t.Fatalf("loaded = %#v", loaded)
	}
	if _, ok := document["claudeAiOauth"]; ok {
		t.Fatal("api key document still has claudeAiOauth")
	}
}

func TestStoreRoundTripAuthScheme(t *testing.T) {
	path := filepath.Join(t.TempDir(), "credentials.json")
	store := NewStore(path)
	if _, err := store.Save(Credential{
		Type:       TypeAPIKey,
		APIKey:     "sk-ant-api03-live",
		AuthScheme: AuthSchemeBearer,
	}, nil); err != nil {
		t.Fatal(err)
	}
	loaded, _, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	if loaded.ResolvedAuthScheme() != AuthSchemeBearer {
		t.Fatalf("scheme = %q", loaded.AuthScheme)
	}
}

func TestDecodeImportAPIKey(t *testing.T) {
	cred, err := DecodeImport(strings.NewReader(`{"type":"apikey","api_key":"sk-ant-api03-imported","email":"hidden@example.com"}`), 4096)
	if err != nil {
		t.Fatal(err)
	}
	if !cred.IsAPIKey() || cred.Token() != "sk-ant-api03-imported" {
		t.Fatalf("decoded = %#v", cred)
	}
	if cred.Email != "" {
		t.Fatalf("email should be ignored on import, got %q", cred.Email)
	}
}

func TestStoreSaveExcludesAndStripsEmail(t *testing.T) {
	path := filepath.Join(t.TempDir(), "credentials.json")
	seed := `{
		"email": "top@example.com",
		"emailAddress": "top-addr@example.com",
		"email_address": "top-snake@example.com",
		"claudeAiOauth": {
			"accessToken": "old-access",
			"refreshToken": "old-refresh",
			"expiresAt": 1900000000000,
			"email": "oauth@example.com",
			"emailAddress": "oauth-addr@example.com",
			"email_address": "oauth-snake@example.com",
			"accountUuid": "acct-1",
			"orgUuid": "org-1"
		}
	}`
	if err := os.WriteFile(path, []byte(seed), 0o600); err != nil {
		t.Fatal(err)
	}
	store := NewStore(path)
	current, document, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	if current.Email != "" {
		t.Fatalf("load should not expose email, got %q", current.Email)
	}
	current.AccessToken = "new-access"
	current.Email = "should-not-write@example.com"
	if _, err := store.Save(current, document); err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	text := string(raw)
	for _, forbidden := range []string{"example.com", `"email"`, "emailAddress", "email_address"} {
		if strings.Contains(text, forbidden) {
			t.Fatalf("saved OAuth credentials still contain %s: %s", forbidden, text)
		}
	}

	apiSeed := map[string]any{
		"email": "api-top@example.com",
		"anthropicApiKey": map[string]any{
			"apiKey":        "sk-ant-api03-old",
			"email":         "api@example.com",
			"emailAddress":  "api-addr@example.com",
			"email_address": "api-snake@example.com",
		},
	}
	if _, err := store.Save(Credential{
		Type:   TypeAPIKey,
		APIKey: "sk-ant-api03-new",
		Email:  "should-not-write@example.com",
	}, apiSeed); err != nil {
		t.Fatal(err)
	}
	rawAPI, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	apiText := string(rawAPI)
	for _, forbidden := range []string{"example.com", `"email"`, "emailAddress", "email_address"} {
		if strings.Contains(apiText, forbidden) {
			t.Fatalf("saved API key credentials still contain %s: %s", forbidden, apiText)
		}
	}
}

func TestStoreTransitionFromAPIKeyToOAuthAndSetupTokenToOAuth(t *testing.T) {
	path := filepath.Join(t.TempDir(), "credentials.json")
	store := NewStore(path)

	futureGen := time.Now().Add(time.Hour).UnixMilli()
	savedAPI, err := store.Save(Credential{
		Type:       TypeAPIKey,
		APIKey:     "sk-ant-api03-initial",
		BaseURL:    "https://proxy.example.test",
		Generation: futureGen,
	}, nil)
	if err != nil {
		t.Fatal(err)
	}

	// Clearing BaseURL on an API key update removes stale baseUrl / base_url.
	_, docAfterAPI, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	docAfterAPI["anthropicApiKey"].(map[string]any)["base_url"] = "https://legacy.example.test"
	if _, err := store.Save(Credential{
		Type:   TypeAPIKey,
		APIKey: "sk-ant-api03-updated",
	}, docAfterAPI); err != nil {
		t.Fatal(err)
	}
	loadedAPI, docClearedBase, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	if loadedAPI.BaseURL != "" {
		t.Fatalf("expected cleared BaseURL, got %q", loadedAPI.BaseURL)
	}

	// Transitioning from API key to official-setup-token removes anthropicApiKey
	// and advances generation monotonically beyond top-level kinGeneration.
	savedSetup, err := store.Save(Credential{
		Type:        TypeOfficialSetupToken,
		AccessToken: "sk-ant-oat01-setup",
		ExpiresAt:   time.Now().Add(24 * time.Hour).UnixMilli(),
	}, docClearedBase)
	if err != nil {
		t.Fatal(err)
	}
	if savedSetup.Generation <= savedAPI.Generation {
		t.Fatalf("generation regressed across apikey->setup transition: got %d <= %d", savedSetup.Generation, savedAPI.Generation)
	}
	loadedSetup, docSetup, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	if loadedSetup.Type != TypeOfficialSetupToken || loadedSetup.IsAPIKey() || loadedSetup.Token() != "sk-ant-oat01-setup" {
		t.Fatalf("loaded after apikey->setup transition = %#v", loadedSetup)
	}
	if _, ok := docSetup["anthropicApiKey"]; ok {
		t.Fatalf("anthropicApiKey must be removed when saving non-API-key credential: %#v", docSetup)
	}

	// Transitioning from official-setup-token to refreshable OAuth clears claudeAiOauth.type
	// so Load() reports TypeOAuth and NeedsRefresh() re-enables OAuth refresh.
	nearExpiry := time.Now().Add(30 * time.Second).UnixMilli()
	if _, err := store.Save(Credential{
		Type:         TypeOAuth,
		AccessToken:  "sk-ant-oat01-oauth",
		RefreshToken: "sk-ant-ort01-refresh",
		ExpiresAt:    nearExpiry,
	}, docSetup); err != nil {
		t.Fatal(err)
	}
	loadedOAuth, docOAuth, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	if loadedOAuth.Type != TypeOAuth || loadedOAuth.RefreshToken != "sk-ant-ort01-refresh" {
		t.Fatalf("loaded after setup->oauth transition = %#v", loadedOAuth)
	}
	if !loadedOAuth.NeedsRefresh(time.Now(), 5*time.Minute) {
		t.Fatal("refreshable OAuth credential after setup->oauth transition must report NeedsRefresh")
	}

	// Injecting legacy snake_case refresh_token and switching back to official-setup-token strips both keys.
	docOAuth["claudeAiOauth"].(map[string]any)["refresh_token"] = "sk-ant-ort01-legacy-snake"
	if _, err := store.Save(Credential{
		Type:        TypeOfficialSetupToken,
		AccessToken: "sk-ant-oat01-setup-2",
		ExpiresAt:   time.Now().Add(24 * time.Hour).UnixMilli(),
	}, docOAuth); err != nil {
		t.Fatal(err)
	}
	loadedClean, _, err := store.Load()
	if err != nil {
		t.Fatal(err)
	}
	if loadedClean.RefreshToken != "" {
		t.Fatalf("snake_case refresh_token leaked back after official-setup-token save: %q", loadedClean.RefreshToken)
	}
}
