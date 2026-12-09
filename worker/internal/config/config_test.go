package config

import (
	"fmt"
	"os"
	"path/filepath"
	"testing"
)

func TestLoadRuntimeKindDefaultsDocker(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "worker.json")
	sock := filepath.ToSlash(filepath.Join(dir, "worker.sock"))
	cred := filepath.ToSlash(filepath.Join(dir, "credentials.json"))
	raw := fmt.Sprintf(`{
  "vm_id": "vm-01",
  "socket_path": %q,
  "credential_path": %q,
  "proxy_url": "socks5h://127.0.0.1:1080",
  "proxy_required": true,
  "test_endpoints": true,
  "anthropic_base_url": "http://127.0.0.1:9",
  "oauth_token_url": "http://127.0.0.1:9"
}`, sock, cred)
	if err := os.WriteFile(path, []byte(raw), 0o600); err != nil {
		t.Fatal(err)
	}
	cfg, err := Load(path)
	if err != nil {
		t.Fatal(err)
	}
	if cfg.RuntimeKind != "docker" {
		t.Fatalf("RuntimeKind=%q", cfg.RuntimeKind)
	}
	if cfg.ConfigPath != path {
		t.Fatalf("ConfigPath=%q", cfg.ConfigPath)
	}
	if cfg.FirstByteSecs != DefaultFirstByteSecs {
		t.Fatalf("FirstByteSecs=%d", cfg.FirstByteSecs)
	}
	if cfg.IdleTimeoutSecs != DefaultIdleTimeoutSecs {
		t.Fatalf("IdleTimeoutSecs=%d", cfg.IdleTimeoutSecs)
	}
	if cfg.RequestTimeoutSec != DefaultRequestTimeoutSecs {
		t.Fatalf("RequestTimeoutSec=%d", cfg.RequestTimeoutSec)
	}
}

func TestLoadTransparentAllowsEmptyProxyURL(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "worker.json")
	sock := filepath.ToSlash(filepath.Join(dir, "worker.sock"))
	cred := filepath.ToSlash(filepath.Join(dir, "credentials.json"))
	raw := fmt.Sprintf(`{
  "vm_id": "vm-01",
  "socket_path": %q,
  "credential_path": %q,
  "proxy_url": "",
  "proxy_required": false,
  "egress_mode": "transparent",
  "test_endpoints": true,
  "anthropic_base_url": "http://127.0.0.1:9",
  "oauth_token_url": "http://127.0.0.1:9"
}`, sock, cred)
	if err := os.WriteFile(path, []byte(raw), 0o600); err != nil {
		t.Fatal(err)
	}
	cfg, err := Load(path)
	if err != nil {
		t.Fatal(err)
	}
	if cfg.EgressMode != "transparent" {
		t.Fatalf("EgressMode=%q", cfg.EgressMode)
	}
	if cfg.ProxyURL != "" {
		t.Fatalf("ProxyURL=%q", cfg.ProxyURL)
	}
}

func TestFromEnvReadsEgressModeAndIdentityFields(t *testing.T) {
	dir := t.TempDir()
	t.Setenv("KIN_VM_ID", "vm-env-01")
	t.Setenv("KIN_WORKER_SOCKET", filepath.Join(dir, "worker.sock"))
	t.Setenv("KIN_CREDENTIAL_PATH", filepath.Join(dir, "credentials.json"))
	t.Setenv("KIN_PROXY_URL", "")
	t.Setenv("KIN_PROXY_REQUIRED", "true")
	t.Setenv("KIN_EGRESS_MODE", "transparent")
	t.Setenv("KIN_ANTHROPIC_BASE_URL", "")
	t.Setenv("KIN_OAUTH_TOKEN_URL", "")
	t.Setenv("KIN_WORKER_TEST_ENDPOINTS", "false")
	t.Setenv("KIN_OAUTH_USER_AGENT", "claude-cli/2.1.337")
	t.Setenv("KIN_CLI_VERSION", "2.1.337")

	cfg, err := FromEnv()
	if err != nil {
		t.Fatalf("FromEnv failed in transparent egress mode: %v", err)
	}
	if cfg.EgressMode != "transparent" {
		t.Fatalf("EgressMode=%q", cfg.EgressMode)
	}
	if cfg.OAuthUserAgent != "claude-cli/2.1.337" {
		t.Fatalf("OAuthUserAgent=%q", cfg.OAuthUserAgent)
	}
	if cfg.CLIVersion != "2.1.337" {
		t.Fatalf("CLIVersion=%q", cfg.CLIVersion)
	}
}

func TestValidateRejectsEmptyHostAndUserinfoEndpoints(t *testing.T) {
	dir := t.TempDir()
	base := Config{
		VMID:             "vm-01",
		SocketPath:       filepath.Join(dir, "worker.sock"),
		CredentialPath:   filepath.Join(dir, "credentials.json"),
		ProxyRequired:    false,
		AnthropicBaseURL: "https://api.anthropic.com",
		OAuthTokenURL:    "https://platform.claude.com/v1/oauth/token",
		DeliveryMode:     "realtime",
	}

	emptyHost := base
	emptyHost.TestEndpoints = true
	emptyHost.AnthropicBaseURL = "http:///v1"
	if err := emptyHost.Validate(); err == nil {
		t.Fatal("expected empty endpoint host to be rejected")
	}

	withUserinfo := base
	withUserinfo.AnthropicBaseURL = "https://user:secret@api.anthropic.com"
	if err := withUserinfo.Validate(); err == nil {
		t.Fatal("expected endpoint with userinfo credentials to be rejected")
	}
}

func TestLoadAndFromEnvTrimWhitespaceAndValidateProxyPort(t *testing.T) {
	dir := t.TempDir()
	path := filepath.Join(dir, "worker-trim.json")
	sock := filepath.ToSlash(filepath.Join(dir, "worker.sock"))
	cred := filepath.ToSlash(filepath.Join(dir, "credentials.json"))
	raw := fmt.Sprintf(`{
  "vm_id": "  vm-trim-01  ",
  "socket_path": "  %s  ",
  "credential_path": "  %s  ",
  "proxy_url": "   ",
  "proxy_required": true,
  "egress_mode": "  transparent\n",
  "delivery_mode": "  realtime  ",
  "runtime_kind": "  kvm  ",
  "test_endpoints": true,
  "anthropic_base_url": "  http://127.0.0.1:9  ",
  "oauth_token_url": "  http://127.0.0.1:9  "
}`, sock, cred)
	if err := os.WriteFile(path, []byte(raw), 0o600); err != nil {
		t.Fatal(err)
	}
	cfg, err := Load(path)
	if err != nil {
		t.Fatalf("Load failed on whitespace-padded config: %v", err)
	}
	if cfg.VMID != "vm-trim-01" || cfg.EgressMode != "transparent" || cfg.ProxyURL != "" || cfg.RuntimeKind != "kvm" {
		t.Fatalf("unexpected normalized config: %+v", cfg)
	}

	for _, badProxy := range []string{"socks5h://127.0.0.1:0", "socks5h://127.0.0.1:70000", "http://127.0.0.1:99999"} {
		bad := cfg
		bad.EgressMode = "socks"
		bad.ProxyURL = badProxy
		if err := bad.Validate(); err == nil {
			t.Fatalf("expected out-of-range proxy port %q to fail validation", badProxy)
		}
	}

	t.Setenv("KIN_VM_ID", "vm-env-limits")
	t.Setenv("KIN_WORKER_SOCKET", sock)
	t.Setenv("KIN_CREDENTIAL_PATH", cred)
	t.Setenv("KIN_PROXY_REQUIRED", "true")
	t.Setenv("KIN_EGRESS_MODE", " transparent ")
	t.Setenv("KIN_WORKER_MAX_REQUEST_BYTES", "8388608")
	t.Setenv("KIN_WORKER_MAX_RESPONSE_BYTES", "16777216")
	t.Setenv("KIN_WORKER_MAX_EVENT_BYTES", "4194304")
	envCfg, err := FromEnv()
	if err != nil {
		t.Fatalf("FromEnv failed: %v", err)
	}
	if envCfg.EgressMode != "transparent" || envCfg.MaxRequestBytes != 8<<20 || envCfg.MaxResponseBytes != 16<<20 || envCfg.MaxEventBytes != 4<<20 {
		t.Fatalf("unexpected FromEnv limits/egress: %+v", envCfg)
	}
}
