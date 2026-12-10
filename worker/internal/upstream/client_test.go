package upstream

import (
	"context"
	"crypto/tls"
	"encoding/binary"
	"encoding/json"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"path/filepath"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"github.com/dofastted/kin-gateway/worker/internal/credential"
	kinoauth "github.com/dofastted/kin-gateway/worker/internal/oauth"
	kinproxy "github.com/dofastted/kin-gateway/worker/internal/proxy"
	"github.com/imroc/req/v3"
	utls "github.com/refraction-networking/utls"
)

func TestAllowedHeaderKeepsCapturedIdentityAndDropsSecrets(t *testing.T) {
	for _, key := range []string{
		"Accept",
		"User-Agent",
		"anthropic-beta",
		"anthropic-dangerous-direct-browser-access",
		"x-claude-code-agent-id",
		"x-claude-code-parent-agent-id",
		"x-claude-code-prompt-id",
		"x-claude-code-request-class",
		"x-claude-code-session-id",
		"x-client-request-id",
		"X-Stainless-Package-Version",
		"X-Stainless-Timeout",
	} {
		if !allowedHeader(key) {
			t.Errorf("allowedHeader(%q) = false", key)
		}
	}
	for _, key := range []string{"Authorization", "Cookie", "X-Api-Key", "Set-Cookie"} {
		if allowedHeader(key) {
			t.Errorf("allowedHeader(%q) = true", key)
		}
	}
}

func TestRefreshAndMessagesUseSameSOCKSProxy(t *testing.T) {
	var pathsMu sync.Mutex
	var paths []string
	anthropic := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		pathsMu.Lock()
		paths = append(paths, request.URL.Path)
		pathsMu.Unlock()
		writer.Header().Set("Content-Type", "application/json")
		if request.URL.Path == "/oauth/token" {
			_, _ = writer.Write([]byte(`{"access_token":"access-new","refresh_token":"refresh-new","expires_in":28800}`))
			return
		}
		if request.Header.Get("Authorization") != "Bearer access-new" {
			t.Errorf("messages authorization = %q", request.Header.Get("Authorization"))
		}
		_, _ = writer.Write([]byte(`{"type":"message","id":"msg_1","role":"assistant","content":[],"usage":{"input_tokens":1,"output_tokens":1}}`))
	}))
	defer anthropic.Close()

	proxyURL, proxyConnections, closeProxy := startRelaySOCKS(t)
	defer closeProxy()
	dialer, err := kinproxy.New(proxyURL, time.Second)
	if err != nil {
		t.Fatal(err)
	}
	transport := &http.Transport{DialContext: dialer.DialContext}
	httpClient := &http.Client{Transport: transport, Timeout: 5 * time.Second}
	store := credential.NewStore(filepath.Join(t.TempDir(), "credentials.json"))
	if _, err = store.Save(credential.Credential{
		AccessToken:  "access-old",
		RefreshToken: "refresh-old",
		ExpiresAt:    time.Now().Add(-time.Minute).UnixMilli(),
	}, nil); err != nil {
		t.Fatal(err)
	}
	refresher := &kinoauth.Refresher{
		Store:    store,
		Client:   httpClient,
		TokenURL: anthropic.URL + "/oauth/token",
		MaxTries: 1,
	}
	base, _ := url.Parse(anthropic.URL)
	client := &Client{
		HTTP:          httpClient,
		Store:         store,
		Refresher:     refresher,
		AnthropicBase: base,
	}
	body, _ := json.Marshal(map[string]any{
		"model":    "claude-test",
		"messages": []map[string]any{{"role": "user", "content": "hi"}},
	})
	response, err := client.Messages(context.Background(), body, nil)
	if err != nil {
		t.Fatal(err)
	}
	_ = response.Body.Close()
	pathsMu.Lock()
	gotPaths := append([]string(nil), paths...)
	pathsMu.Unlock()
	if len(gotPaths) != 2 || gotPaths[0] != "/oauth/token" || gotPaths[1] != "/v1/messages" {
		t.Fatalf("upstream paths = %v", gotPaths)
	}
	if proxyConnections.Load() == 0 {
		t.Fatal("refresh/messages bypassed SOCKS proxy")
	}
	current, err := store.Status()
	if err != nil {
		t.Fatal(err)
	}
	if current.AccessToken != "access-new" || current.RefreshToken != "refresh-new" {
		t.Fatalf("credential did not rotate: %#v", current)
	}
}

func TestAPIKeyMessagesUseXApiKey(t *testing.T) {
	anthropic := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		if request.Header.Get("Authorization") != "" {
			t.Errorf("authorization = %q", request.Header.Get("Authorization"))
		}
		if request.Header.Get("X-Api-Key") != "sk-ant-api03-live" {
			t.Errorf("x-api-key = %q", request.Header.Get("X-Api-Key"))
		}
		writer.Header().Set("Content-Type", "application/json")
		_, _ = writer.Write([]byte(`{"type":"message","id":"msg_1","role":"assistant","content":[],"usage":{"input_tokens":1,"output_tokens":1}}`))
	}))
	defer anthropic.Close()
	store := credential.NewStore(filepath.Join(t.TempDir(), "credentials.json"))
	if _, err := store.Save(credential.Credential{
		Type:   credential.TypeAPIKey,
		APIKey: "sk-ant-api03-live",
	}, nil); err != nil {
		t.Fatal(err)
	}
	base, _ := url.Parse(anthropic.URL)
	client := &Client{
		HTTP:          anthropic.Client(),
		Store:         store,
		AnthropicBase: base,
	}
	body, _ := json.Marshal(map[string]any{
		"model":    "claude-test",
		"messages": []map[string]any{{"role": "user", "content": "hi"}},
	})
	response, err := client.Messages(context.Background(), body, nil)
	if err != nil {
		t.Fatal(err)
	}
	_ = response.Body.Close()
}

func TestSetupTokenMessagesUseBearer(t *testing.T) {
	anthropic := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		if request.Header.Get("Authorization") != "Bearer sk-ant-oat01-live" {
			t.Errorf("authorization = %q", request.Header.Get("Authorization"))
		}
		if request.Header.Get("X-Api-Key") != "" {
			t.Errorf("x-api-key = %q", request.Header.Get("X-Api-Key"))
		}
		writer.Header().Set("Content-Type", "application/json")
		_, _ = writer.Write([]byte(`{"type":"message","id":"msg_1"}`))
	}))
	defer anthropic.Close()
	store := credential.NewStore(filepath.Join(t.TempDir(), "credentials.json"))
	if _, err := store.Save(credential.Credential{
		Type:        credential.TypeSetupToken,
		AccessToken: "sk-ant-oat01-live",
	}, nil); err != nil {
		t.Fatal(err)
	}
	base, _ := url.Parse(anthropic.URL)
	client := &Client{HTTP: anthropic.Client(), Store: store, AnthropicBase: base}
	response, err := client.Messages(context.Background(), []byte(`{"model":"claude-test","messages":[]}`), nil)
	if err != nil {
		t.Fatal(err)
	}
	_ = response.Body.Close()
}

func TestAPIKeyMessagesUseBearerWhenSchemeSet(t *testing.T) {
	anthropic := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		if request.Header.Get("Authorization") != "Bearer sk-ant-api03-live" {
			t.Errorf("authorization = %q", request.Header.Get("Authorization"))
		}
		if request.Header.Get("X-Api-Key") != "" {
			t.Errorf("x-api-key = %q", request.Header.Get("X-Api-Key"))
		}
		writer.Header().Set("Content-Type", "application/json")
		_, _ = writer.Write([]byte(`{"type":"message","id":"msg_1"}`))
	}))
	defer anthropic.Close()
	store := credential.NewStore(filepath.Join(t.TempDir(), "credentials.json"))
	if _, err := store.Save(credential.Credential{
		Type:       credential.TypeAPIKey,
		APIKey:     "sk-ant-api03-live",
		AuthScheme: credential.AuthSchemeBearer,
	}, nil); err != nil {
		t.Fatal(err)
	}
	base, _ := url.Parse(anthropic.URL)
	client := &Client{HTTP: anthropic.Client(), Store: store, AnthropicBase: base}
	response, err := client.Messages(context.Background(), []byte(`{"model":"claude-test","messages":[]}`), nil)
	if err != nil {
		t.Fatal(err)
	}
	_ = response.Body.Close()
}

func TestOAuthTransportNeverAllowsDirectFallback(t *testing.T) {
	if _, err := NewOAuthHTTPClient("", true, time.Second); err == nil {
		t.Fatal("OAuth client allowed missing SOCKS when proxy_required")
	}
	client, err := NewOAuthHTTPClient("", false, time.Second)
	if err != nil || client == nil {
		t.Fatal("empty proxy should still construct when proxy_required=false")
	}
}

func TestInferenceTransportRequiresSlotSOCKSWhenProxyRequired(t *testing.T) {
	if _, err := NewHTTPClient("", true, time.Second); err == nil {
		t.Fatal("inference client allowed missing SOCKS when proxy_required")
	}
}

func TestNewHTTPClientZeroTimeoutDisablesDeadline(t *testing.T) {
	client, err := NewHTTPClient("", false, 0)
	if err != nil {
		t.Fatal(err)
	}
	if client.Timeout != 0 {
		t.Fatalf("Timeout=%v, want 0 (no overall request deadline)", client.Timeout)
	}
}

func TestTransparentClientDialsOriginDirectly(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(writer http.ResponseWriter, request *http.Request) {
		writer.WriteHeader(204)
	}))
	defer upstream.Close()
	client, err := NewTransparentHTTPClient(time.Second)
	if err != nil {
		t.Fatal(err)
	}
	res, err := client.Get(upstream.URL)
	if err != nil {
		t.Fatal(err)
	}
	_ = res.Body.Close()
	if res.StatusCode != 204 {
		t.Fatalf("status=%d", res.StatusCode)
	}
}
func TestInferenceAndOAuthClientsAreDistinct(t *testing.T) {
	proxyURL, _, closeProxy := startRelaySOCKS(t)
	defer closeProxy()
	infer, err := NewHTTPClient(proxyURL, true, time.Second)
	if err != nil {
		t.Fatal(err)
	}
	oauth, err := NewOAuthHTTPClient(proxyURL, true, time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if infer.Transport == nil || oauth.Transport == nil {
		t.Fatal("missing transport")
	}
	if infer.Transport == oauth.Transport {
		t.Fatal("inference and OAuth share a transport")
	}
}

func TestOAuthClientsPropagateTimeout(t *testing.T) {
	proxyURL, _, closeProxy := startRelaySOCKS(t)
	defer closeProxy()

	proxied, err := NewOAuthHTTPClient(proxyURL, true, 17*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if proxied.Timeout != 17*time.Second {
		t.Fatalf("NewOAuthHTTPClient Timeout = %v, want 17s", proxied.Timeout)
	}

	proxiedDefault, err := NewOAuthHTTPClient(proxyURL, true, 0)
	if err != nil {
		t.Fatal(err)
	}
	if proxiedDefault.Timeout != 60*time.Second {
		t.Fatalf("NewOAuthHTTPClient default Timeout = %v, want 60s", proxiedDefault.Timeout)
	}

	refused, err := NewOAuthHTTPClient("", false, 19*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if refused.Timeout != 19*time.Second {
		t.Fatalf("refuseHTTPClient Timeout = %v, want 19s", refused.Timeout)
	}

	transparent, err := NewTransparentOAuthHTTPClient(23 * time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if transparent.Timeout != 23*time.Second {
		t.Fatalf("NewTransparentOAuthHTTPClient Timeout = %v, want 23s", transparent.Timeout)
	}

	transparentDefault, err := NewTransparentOAuthHTTPClient(0)
	if err != nil {
		t.Fatal(err)
	}
	if transparentDefault.Timeout != 60*time.Second {
		t.Fatalf("NewTransparentOAuthHTTPClient default Timeout = %v, want 60s", transparentDefault.Timeout)
	}

	anthropicOAuth, err := NewAnthropicOAuthHTTPClient(proxyURL, true, 17*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if anthropicOAuth.Timeout != 17*time.Second {
		t.Fatalf("NewAnthropicOAuthHTTPClient Timeout = %v, want 17s", anthropicOAuth.Timeout)
	}
	anthropicTransparent, err := NewTransparentAnthropicOAuthHTTPClient(23 * time.Second)
	if err != nil {
		t.Fatal(err)
	}
	if anthropicTransparent.Timeout != 23*time.Second {
		t.Fatalf("NewTransparentAnthropicOAuthHTTPClient Timeout = %v, want 23s", anthropicTransparent.Timeout)
	}
}

func TestSameOriginNormalizesHTTPSPortCaseInsensitively(t *testing.T) {
	upper := &url.URL{Scheme: "HTTPS", Host: "api.anthropic.com"}
	explicit := &url.URL{Scheme: "https", Host: "api.anthropic.com:443"}
	if !sameOrigin(upper, explicit) {
		t.Fatalf("sameOrigin(%q, %q) = false, want true", upper, explicit)
	}
}

func TestAnthropicOAuthHTTPClientForcesHTTP1ALPN(t *testing.T) {
	spec := node24HTTP1ClientHelloSpecValue()
	var alpn []string
	for _, ext := range spec.Extensions {
		if a, ok := ext.(*utls.ALPNExtension); ok {
			alpn = append(alpn, a.AlpnProtocols...)
		}
	}
	if len(alpn) != 1 || alpn[0] != "http/1.1" {
		t.Fatalf("node24HTTP1ClientHelloSpecValue ALPN = %v, want [http/1.1]", alpn)
	}

	var mu sync.Mutex
	var protos []string
	var alpns []string
	var offeredALPN [][]string
	srv := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		mu.Lock()
		protos = append(protos, r.Proto)
		if r.TLS != nil {
			alpns = append(alpns, r.TLS.NegotiatedProtocol)
		}
		mu.Unlock()
		w.WriteHeader(http.StatusNoContent)
	}))
	srv.EnableHTTP2 = true
	srv.TLS = &tls.Config{
		NextProtos: []string{"h2", "http/1.1"},
		GetConfigForClient: func(chi *tls.ClientHelloInfo) (*tls.Config, error) {
			mu.Lock()
			offeredALPN = append(offeredALPN, append([]string(nil), chi.SupportedProtos...))
			mu.Unlock()
			return nil, nil
		},
	}
	srv.StartTLS()
	defer srv.Close()

	anthropicClient, err := NewTransparentAnthropicOAuthHTTPClient(5 * time.Second)
	if err != nil {
		t.Fatal(err)
	}
	tr, ok := anthropicClient.Transport.(*req.Transport)
	if !ok {
		t.Fatalf("unexpected transport type %T", anthropicClient.Transport)
	}
	tr.TLSClientConfig.InsecureSkipVerify = true
	res, err := anthropicClient.Get(srv.URL + "/api/oauth/usage")
	if err != nil {
		t.Fatal(err)
	}
	_ = res.Body.Close()
	if res.StatusCode != http.StatusNoContent {
		t.Fatalf("status = %d, want 204", res.StatusCode)
	}

	chromeClient, err := NewTransparentOAuthHTTPClient(5 * time.Second)
	if err != nil {
		t.Fatal(err)
	}
	chromeTr, ok := chromeClient.Transport.(*req.Transport)
	if !ok {
		t.Fatalf("unexpected chrome transport type %T", chromeClient.Transport)
	}
	chromeTr.TLSClientConfig.InsecureSkipVerify = true
	res2, err := chromeClient.Get(srv.URL + "/oauth/token")
	if err != nil {
		t.Fatal(err)
	}
	_ = res2.Body.Close()

	mu.Lock()
	defer mu.Unlock()
	if len(protos) != 2 || len(alpns) != 2 || len(offeredALPN) != 2 {
		t.Fatalf("captured protos=%v alpns=%v offered=%v, want 2 requests", protos, alpns, offeredALPN)
	}
	if len(offeredALPN[0]) != 1 || offeredALPN[0][0] != "http/1.1" {
		t.Fatalf("Anthropic OAuth client offered ALPN=%v, want [http/1.1]", offeredALPN[0])
	}
	if protos[0] != "HTTP/1.1" || alpns[0] != "http/1.1" {
		t.Fatalf("Anthropic OAuth client used proto=%q alpn=%q (offered=%v), want HTTP/1.1 / http/1.1", protos[0], alpns[0], offeredALPN[0])
	}
	if protos[1] != "HTTP/2.0" || alpns[1] != "h2" {
		t.Fatalf("Control Chrome OAuth client used proto=%q alpn=%q, want HTTP/2.0 / h2", protos[1], alpns[1])
	}
}

func startRelaySOCKS(t *testing.T) (string, *atomic.Int32, func()) {
	t.Helper()
	listener, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	var connections atomic.Int32
	done := make(chan struct{})
	go func() {
		for {
			conn, acceptErr := listener.Accept()
			if acceptErr != nil {
				return
			}
			connections.Add(1)
			go relaySOCKSConnection(conn, done)
		}
	}()
	return "socks5h://" + listener.Addr().String(), &connections, func() {
		close(done)
		_ = listener.Close()
	}
}

func relaySOCKSConnection(client net.Conn, done <-chan struct{}) {
	defer client.Close()
	head := make([]byte, 2)
	if _, err := io.ReadFull(client, head); err != nil {
		return
	}
	methods := make([]byte, int(head[1]))
	if _, err := io.ReadFull(client, methods); err != nil {
		return
	}
	_, _ = client.Write([]byte{0x05, 0x00})
	requestHead := make([]byte, 4)
	if _, err := io.ReadFull(client, requestHead); err != nil {
		return
	}
	var host string
	switch requestHead[3] {
	case 0x01:
		raw := make([]byte, 4)
		_, _ = io.ReadFull(client, raw)
		host = net.IP(raw).String()
	case 0x03:
		length := make([]byte, 1)
		_, _ = io.ReadFull(client, length)
		raw := make([]byte, int(length[0]))
		_, _ = io.ReadFull(client, raw)
		host = string(raw)
	default:
		return
	}
	portRaw := make([]byte, 2)
	_, _ = io.ReadFull(client, portRaw)
	target := net.JoinHostPort(host, uint16String(binary.BigEndian.Uint16(portRaw)))
	upstreamConn, err := net.DialTimeout("tcp", target, time.Second)
	if err != nil {
		_, _ = client.Write([]byte{0x05, 0x05, 0x00, 0x01, 0, 0, 0, 0, 0, 0})
		return
	}
	defer upstreamConn.Close()
	_, _ = client.Write([]byte{0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0, 1})
	go io.Copy(upstreamConn, client)
	finished := make(chan struct{})
	go func() {
		_, _ = io.Copy(client, upstreamConn)
		close(finished)
	}()
	select {
	case <-finished:
	case <-done:
	}
}

func uint16String(value uint16) string {
	if value == 0 {
		return "0"
	}
	var buffer [5]byte
	index := len(buffer)
	number := int(value)
	for number > 0 {
		index--
		buffer[index] = byte('0' + number%10)
		number /= 10
	}
	return string(buffer[index:])
}
