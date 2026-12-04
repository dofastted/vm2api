package k8sgate

import (
	"bufio"
	"bytes"
	"context"
	"crypto/sha256"
	"crypto/tls"
	"crypto/x509"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

const (
	testAdminToken    = "admin_token_0123456789abcdef0123456789abcdef"
	testDispatchToken = "dispatch_tok_fedcba9876543210fedcba9876543210"
	testKernelToken   = "kernel_token_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
	otherClusterToken = "other_clust_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
)

type fakeKubeAPI struct {
	mu       sync.Mutex
	calls    []string
	nodes    []map[string]any
	services map[string]map[string]any
	sts      map[string]map[string]any
	pods     map[string]map[string]any
	secrets  map[string]map[string]any
	server   *httptest.Server
}

func newFakeKubeAPI(t *testing.T) *fakeKubeAPI {
	t.Helper()
	fk := &fakeKubeAPI{
		nodes: []map[string]any{
			{
				"metadata": map[string]any{
					"name": "worker-1",
					"labels": map[string]any{
						"vm2api.org/crag-sandbox-verified": "true",
						"vm2api.org/egress-isolated":       "true",
					},
				},
				"status": map[string]any{
					"conditions": []any{map[string]any{"type": "Ready", "status": "True"}},
				},
			},
		},
		services: map[string]map[string]any{},
		sts:      map[string]map[string]any{},
		pods:     map[string]map[string]any{},
		secrets:  map[string]map[string]any{},
	}
	fk.server = httptest.NewServer(http.HandlerFunc(fk.handle))
	t.Cleanup(fk.server.Close)
	return fk
}

func (fk *fakeKubeAPI) callCount() int {
	fk.mu.Lock()
	defer fk.mu.Unlock()
	return len(fk.calls)
}

func (fk *fakeKubeAPI) resetCalls() {
	fk.mu.Lock()
	defer fk.mu.Unlock()
	fk.calls = nil
}

func (fk *fakeKubeAPI) handle(w http.ResponseWriter, r *http.Request) {
	fk.mu.Lock()
	defer fk.mu.Unlock()
	fk.calls = append(fk.calls, r.Method+" "+r.URL.Path)

	writeJSON := func(status int, v any) {
		w.Header().Set("Content-Type", "application/json")
		w.WriteHeader(status)
		_ = json.NewEncoder(w).Encode(v)
	}

	p := r.URL.Path
	switch {
	case p == "/version":
		writeJSON(200, map[string]any{"gitVersion": "v1.31.0-fake"})
		return
	case p == "/api/v1/nodes":
		writeJSON(200, map[string]any{"items": fk.nodes})
		return
	case strings.HasPrefix(p, "/api/v1/nodes/"):
		name := strings.TrimPrefix(p, "/api/v1/nodes/")
		for _, n := range fk.nodes {
			if m, _ := n["metadata"].(map[string]any); m["name"] == name {
				writeJSON(200, n)
				return
			}
		}
		writeJSON(404, map[string]any{"message": "not found"})
		return
	}

	if strings.HasPrefix(p, "/api/v1/namespaces/") {
		rest := strings.TrimPrefix(p, "/api/v1/namespaces/")
		parts := strings.Split(rest, "/")
		ns, res := parts[0], parts[1]
		name := ""
		if len(parts) >= 3 {
			name = parts[2]
		}
		key := ns + "/" + name
		switch res {
		case "services":
			switch r.Method {
			case http.MethodGet:
				if obj, ok := fk.services[key]; ok {
					writeJSON(200, obj)
				} else {
					writeJSON(404, map[string]any{"message": "not found"})
				}
				return
			case http.MethodPost:
				var obj map[string]any
				_ = json.NewDecoder(r.Body).Decode(&obj)
				meta, _ := obj["metadata"].(map[string]any)
				fk.services[ns+"/"+meta["name"].(string)] = obj
				writeJSON(201, obj)
				return
			case http.MethodDelete:
				delete(fk.services, key)
				writeJSON(200, map[string]any{"status": "Success"})
				return
			}
		case "pods":
			if obj, ok := fk.pods[key]; ok {
				writeJSON(200, obj)
			} else {
				writeJSON(404, map[string]any{"message": "not found"})
			}
			return
		case "secrets":
			switch r.Method {
			case http.MethodGet:
				if obj, ok := fk.secrets[key]; ok {
					writeJSON(200, obj)
				} else {
					writeJSON(404, map[string]any{"message": "not found"})
				}
				return
			case http.MethodPost:
				var obj map[string]any
				_ = json.NewDecoder(r.Body).Decode(&obj)
				meta, _ := obj["metadata"].(map[string]any)
				fk.secrets[ns+"/"+meta["name"].(string)] = obj
				writeJSON(201, obj)
				return
			case http.MethodPut:
				var obj map[string]any
				_ = json.NewDecoder(r.Body).Decode(&obj)
				fk.secrets[key] = obj
				writeJSON(200, obj)
				return
			case http.MethodDelete:
				delete(fk.secrets, key)
				writeJSON(200, map[string]any{"status": "Success"})
				return
			}
		}
	}

	if strings.HasPrefix(p, "/apis/apps/v1/namespaces/") {
		rest := strings.TrimPrefix(p, "/apis/apps/v1/namespaces/")
		parts := strings.Split(rest, "/")
		ns, res := parts[0], parts[1]
		name := ""
		if len(parts) >= 3 {
			name = parts[2]
		}
		key := ns + "/" + name
		if res == "statefulsets" {
			switch r.Method {
			case http.MethodGet:
				if name == "" {
					items := make([]map[string]any, 0, len(fk.sts))
					for k, obj := range fk.sts {
						if strings.HasPrefix(k, ns+"/") {
							items = append(items, obj)
						}
					}
					writeJSON(200, map[string]any{"items": items})
					return
				}
				if obj, ok := fk.sts[key]; ok {
					writeJSON(200, obj)
				} else {
					writeJSON(404, map[string]any{"message": "not found"})
				}
				return
			case http.MethodPost:
				var obj map[string]any
				_ = json.NewDecoder(r.Body).Decode(&obj)
				meta, _ := obj["metadata"].(map[string]any)
				fk.sts[ns+"/"+meta["name"].(string)] = obj
				writeJSON(201, obj)
				return
			case http.MethodPut:
				var obj map[string]any
				_ = json.NewDecoder(r.Body).Decode(&obj)
				fk.sts[key] = obj
				writeJSON(200, obj)
				return
			case http.MethodPatch:
				obj, ok := fk.sts[key]
				if !ok {
					writeJSON(404, map[string]any{"message": "not found"})
					return
				}
				var patch map[string]any
				_ = json.NewDecoder(r.Body).Decode(&patch)
				if sp, ok := patch["spec"].(map[string]any); ok {
					if cur, ok := obj["spec"].(map[string]any); ok {
						for pk, pv := range sp {
							cur[pk] = pv
						}
					}
				}
				writeJSON(200, obj)
				return
			case http.MethodDelete:
				delete(fk.sts, key)
				writeJSON(200, map[string]any{"status": "Success"})
				return
			}
		}
	}

	writeJSON(404, map[string]any{"message": "unhandled " + p})
}

func startTestGate(t *testing.T, fk *fakeKubeAPI, resolver func(context.Context, string, string, string) (string, error)) (*Server, string) {
	t.Helper()
	srv, err := New(Config{
		Listen:            "127.0.0.1:0",
		TLSDir:            t.TempDir(),
		ClusterID:         "k8s-ext-1",
		AllowedNamespaces: []string{"vm2api"},
		AdminToken:        testAdminToken,
		DispatchToken:     testDispatchToken,
		KubeAPIURL:        fk.server.URL,
		KubeHTTPClient:    fk.server.Client(),
		TargetResolver:    resolver,
	})
	if err != nil {
		t.Fatalf("New gate: %v", err)
	}
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	ctx, cancel := context.WithCancel(context.Background())
	done := make(chan error, 1)
	go func() {
		done <- srv.ServeListener(ctx, tls.NewListener(ln, srv.TLSConfig()))
	}()
	t.Cleanup(func() {
		cancel()
		<-done
	})
	return srv, ln.Addr().String()
}

func pinnedClient(pin string) *http.Client {
	return &http.Client{
		Timeout: 5 * time.Second,
		Transport: &http.Transport{
			TLSClientConfig: &tls.Config{
				MinVersion:         tls.VersionTLS13,
				InsecureSkipVerify: true, // Pin verified in VerifyPeerCertificate below.
				VerifyPeerCertificate: func(rawCerts [][]byte, _ [][]*x509.Certificate) error {
					if len(rawCerts) == 0 {
						return fmt.Errorf("missing peer cert")
					}
					sum := sha256.Sum256(rawCerts[0])
					if hex.EncodeToString(sum[:]) != pin {
						return fmt.Errorf("gate_cert_mismatch")
					}
					return nil
				},
			},
		},
	}
}

func TestConfigValidation(t *testing.T) {
	base := Config{
		Listen:            "127.0.0.1:0",
		TLSDir:            t.TempDir(),
		ClusterID:         "c1",
		AllowedNamespaces: []string{"vm2api"},
		AdminToken:        testAdminToken,
		DispatchToken:     testDispatchToken,
		KubeAPIURL:        "http://127.0.0.1:1",
	}
	if _, err := New(base); err != nil {
		t.Fatalf("expected valid config, got: %v", err)
	}
	sameTok := base
	sameTok.DispatchToken = sameTok.AdminToken
	if _, err := New(sameTok); err == nil {
		t.Fatal("expected error when admin_token == dispatch_token")
	}
	shortTok := base
	shortTok.AdminToken = "too-short"
	if _, err := New(shortTok); err == nil {
		t.Fatal("expected error for short token")
	}
	noNS := base
	noNS.AllowedNamespaces = nil
	if _, err := New(noNS); err == nil {
		t.Fatal("expected error when allowed_namespaces is empty")
	}
}

func TestControlAuthMatrixAndZeroAuditCalls(t *testing.T) {
	fk := newFakeKubeAPI(t)
	srv, addr := startTestGate(t, fk, nil)
	client := pinnedClient(srv.CertSHA256())

	// Seed a secret directly to confirm rejected requests never leak it or trigger K8S API calls.
	fk.secrets["vm2api/vm2api-crag-slot-slot-01"] = map[string]any{
		"data": map[string]any{"oauth.json": "U0VDUkVUX1BMQUlOVEVYVF9WQUxVRQ=="},
	}

	cases := []struct {
		name    string
		headers map[string]string
	}{
		{"no_token", nil},
		{"wrong_admin_token", map[string]string{HeaderAdminToken: "wrong_token_0123456789abcdef0123456789"}},
		{"other_cluster_token", map[string]string{HeaderAdminToken: otherClusterToken}},
		{"dispatch_token_on_admin_route", map[string]string{HeaderAdminToken: testDispatchToken, HeaderDispatchToken: testDispatchToken}},
		{"kernel_token_only", map[string]string{"X-Kin-Internal-Token": testKernelToken}},
	}

	endpoints := []struct {
		method string
		path   string
		body   string
	}{
		{"POST", "/v1/k8s/namespaces/vm2api/crag-slots/slot-01/reconcile", `{}`},
		{"PUT", "/v1/k8s/namespaces/vm2api/secrets/crag-slot/slot-01", `{"string_data":{"k":"v"}}`},
		{"GET", "/v1/k8s/namespaces/vm2api/secrets/crag-slot/slot-01", ""},
	}

	for _, tc := range cases {
		for _, ep := range endpoints {
			fk.resetCalls()
			var bodyReader io.Reader
			if ep.body != "" {
				bodyReader = strings.NewReader(ep.body)
			}
			req, _ := http.NewRequest(ep.method, "https://"+addr+ep.path, bodyReader)
			for k, v := range tc.headers {
				req.Header.Set(k, v)
			}
			resp, err := client.Do(req)
			if err != nil {
				t.Fatalf("%s %s %s failed: %v", tc.name, ep.method, ep.path, err)
			}
			raw, _ := io.ReadAll(resp.Body)
			resp.Body.Close()
			if resp.StatusCode != http.StatusUnauthorized {
				t.Fatalf("%s %s %s: expected 401, got %d (%s)", tc.name, ep.method, ep.path, resp.StatusCode, string(raw))
			}
			if strings.Contains(string(raw), "SECRET_PLAINTEXT_VALUE") || strings.Contains(string(raw), "U0VDUkVUX1BMQUlOVEVYVF9WQUxVRQ==") {
				t.Fatalf("%s leaked secret bytes in response", tc.name)
			}
			if n := fk.callCount(); n != 0 {
				t.Fatalf("%s %s %s: expected 0 K8S API calls on auth reject, got %d", tc.name, ep.method, ep.path, n)
			}
		}
	}

	// Control check: valid admin token on allowed namespace succeeds; disallowed namespace rejected with 0 K8S calls.
	fk.resetCalls()
	badNsReq, _ := http.NewRequest("POST", "https://"+addr+"/v1/k8s/namespaces/kube-system/crag-slots/slot-01/reconcile", strings.NewReader(`{}`))
	badNsReq.Header.Set(HeaderAdminToken, testAdminToken)
	badNsResp, err := client.Do(badNsReq)
	if err != nil {
		t.Fatalf("bad ns req: %v", err)
	}
	badNsResp.Body.Close()
	if badNsResp.StatusCode != http.StatusForbidden {
		t.Fatalf("expected 403 for disallowed namespace, got %d", badNsResp.StatusCode)
	}
	if fk.callCount() != 0 {
		t.Fatalf("expected 0 K8S API calls on forbidden namespace, got %d", fk.callCount())
	}

	// Valid admin token + allowed namespace succeeds & Secret GET returns metadata only.
	okReq, _ := http.NewRequest("GET", "https://"+addr+"/v1/k8s/namespaces/vm2api/secrets/crag-slot/slot-01", nil)
	okReq.Header.Set(HeaderAdminToken, testAdminToken)
	okResp, err := client.Do(okReq)
	if err != nil {
		t.Fatalf("ok secret meta req: %v", err)
	}
	okRaw, _ := io.ReadAll(okResp.Body)
	okResp.Body.Close()
	if okResp.StatusCode != http.StatusOK {
		t.Fatalf("expected 200 for valid secret meta, got %d (%s)", okResp.StatusCode, string(okRaw))
	}
	if strings.Contains(string(okRaw), "U0VDUkVUX1BMQUlOVEVYVF9WQUxVRQ==") {
		t.Fatalf("GET secret metadata leaked base64 secret value: %s", string(okRaw))
	}
}

func TestPinnedCertMismatchBlocksBeforeHTTP(t *testing.T) {
	fk := newFakeKubeAPI(t)
	_, addr := startTestGate(t, fk, nil)
	wrongPinClient := pinnedClient(strings.Repeat("0", 64))
	req, _ := http.NewRequest("GET", "https://"+addr+"/v1/k8s/health", nil)
	req.Header.Set(HeaderAdminToken, testAdminToken)
	if _, err := wrongPinClient.Do(req); err == nil {
		t.Fatal("expected TLS cert pin mismatch error")
	}
	if fk.callCount() != 0 {
		t.Fatalf("cert mismatch should make 0 K8S calls, got %d", fk.callCount())
	}
}

func TestIdempotentReconcileAndD6BaselineEnforcement(t *testing.T) {
	fk := newFakeKubeAPI(t)
	srv, addr := startTestGate(t, fk, nil)
	client := pinnedClient(srv.CertSHA256())

	reconcile := func() (int, map[string]any) {
		req, _ := http.NewRequest("POST", "https://"+addr+"/v1/k8s/namespaces/vm2api/crag-slots/slot-01/reconcile", strings.NewReader(`{"port":17880}`))
		req.Header.Set(HeaderAdminToken, testAdminToken)
		resp, err := client.Do(req)
		if err != nil {
			t.Fatalf("reconcile: %v", err)
		}
		defer resp.Body.Close()
		var out map[string]any
		_ = json.NewDecoder(resp.Body).Decode(&out)
		return resp.StatusCode, out
	}

	status1, body1 := reconcile()
	if status1 != 200 || body1["data"].(map[string]any)["created"] != true {
		t.Fatalf("first reconcile expected created=true, got %d %v", status1, body1)
	}
	// Verify non-privileged Pod template (D6).
	sts := fk.sts["vm2api/vm2api-crag-slot-01"]
	podSpec := sts["spec"].(map[string]any)["template"].(map[string]any)["spec"].(map[string]any)
	c0 := podSpec["containers"].([]any)[0].(map[string]any)
	sc := c0["securityContext"].(map[string]any)
	if sc["privileged"] != false || sc["allowPrivilegeEscalation"] != false {
		t.Fatalf("expected non-privileged container securityContext, got %v", sc)
	}

	status2, body2 := reconcile()
	if status2 != 200 || body2["data"].(map[string]any)["created"] != false || body2["data"].(map[string]any)["updated"] != true {
		t.Fatalf("second reconcile must be idempotent update, got %d %v", status2, body2)
	}
	if len(fk.sts) != 1 || len(fk.services) != 1 {
		t.Fatalf("expected 1 sts & 1 svc after idempotent reconcile, got sts=%d svc=%d", len(fk.sts), len(fk.services))
	}

	// Remove D6 baseline label -> must reject with 409 node_baseline_unverified.
	fk.nodes[0]["metadata"].(map[string]any)["labels"] = map[string]any{}
	status3, body3 := reconcile()
	if status3 != http.StatusConflict {
		t.Fatalf("expected 409 node_baseline_unverified when no verified nodes exist, got %d %v", status3, body3)
	}
}

func TestD4IsolationProofRejectsHeartbeatTimeoutPod404AndUidReuse(t *testing.T) {
	fk := newFakeKubeAPI(t)
	srv, addr := startTestGate(t, fk, nil)
	client := pinnedClient(srv.CertSHA256())

	queryIsolation := func(qs string) map[string]any {
		t.Helper()
		req, _ := http.NewRequest("GET", "https://"+addr+"/v1/k8s/namespaces/vm2api/isolation/crag-slot/slot-01"+qs, nil)
		req.Header.Set(HeaderAdminToken, testAdminToken)
		resp, err := client.Do(req)
		if err != nil {
			t.Fatalf("isolation req %s: %v", qs, err)
		}
		var out map[string]any
		_ = json.NewDecoder(resp.Body).Decode(&out)
		resp.Body.Close()
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("isolation req %s status %d: %v", qs, resp.StatusCode, out)
		}
		return out["data"].(map[string]any)
	}

	// 1. Partitioned node: Ready=Unknown, Pod still assigned to it with old UID.
	fk.nodes[0]["status"] = map[string]any{
		"conditions": []any{map[string]any{"type": "Ready", "status": "Unknown"}},
	}
	fk.pods["vm2api/vm2api-crag-slot-01-0"] = map[string]any{
		"metadata": map[string]any{"name": "vm2api-crag-slot-01-0", "uid": "pod-uid-old"},
		"spec":     map[string]any{"nodeName": "worker-1"},
		"status":   map[string]any{"phase": "Running"},
	}
	d1 := queryIsolation("?previous_pod_uid=pod-uid-old&previous_node_name=worker-1")
	if d1["isolated"] != false || d1["proof_type"] != "node_heartbeat_timeout_not_isolation_proof" {
		t.Fatalf("expected heartbeat timeout rejected as isolation proof, got %v", d1)
	}

	// 2. Force-deleted Pod record (404) without old-node fencing MUST NOT return isolated=true.
	delete(fk.pods, "vm2api/vm2api-crag-slot-01-0")
	d2NoNode := queryIsolation("?previous_pod_uid=pod-uid-old")
	if d2NoNode["isolated"] != false || d2NoNode["proof_type"] != "pod_record_absent_unproven" {
		t.Fatalf("expected Pod 404 without node fencing to be unproven, got %v", d2NoNode)
	}
	d2UnknownNode := queryIsolation("?previous_pod_uid=pod-uid-old&previous_node_name=worker-1")
	if d2UnknownNode["isolated"] != false || d2UnknownNode["proof_type"] != "node_heartbeat_timeout_not_isolation_proof" {
		t.Fatalf("expected Pod 404 with Unknown old node rejected, got %v", d2UnknownNode)
	}

	// 3. StatefulSet recreated Pod with new UID on worker-2 while old node worker-1 is unfenced.
	fk.pods["vm2api/vm2api-crag-slot-01-0"] = map[string]any{
		"metadata": map[string]any{"name": "vm2api-crag-slot-01-0", "uid": "pod-uid-new"},
		"spec":     map[string]any{"nodeName": "worker-2"},
		"status":   map[string]any{"phase": "Running"},
	}
	d3NoNode := queryIsolation("?previous_pod_uid=pod-uid-old")
	if d3NoNode["isolated"] != false || d3NoNode["proof_type"] != "pod_name_reused" {
		t.Fatalf("expected changed Pod UID without fencing rejected as pod_name_reused, got %v", d3NoNode)
	}
	d3UnknownNode := queryIsolation("?previous_pod_uid=pod-uid-old&previous_node_name=worker-1")
	if d3UnknownNode["isolated"] != false || d3UnknownNode["proof_type"] != "node_heartbeat_timeout_not_isolation_proof" {
		t.Fatalf("expected changed Pod UID while old node Ready=Unknown rejected, got %v", d3UnknownNode)
	}
	// Even if worker-1 reports Ready=True without fencing annotation, UID replacement alone is unproven.
	fk.nodes[0]["status"] = map[string]any{
		"conditions": []any{map[string]any{"type": "Ready", "status": "True"}},
	}
	d3UnfencedReady := queryIsolation("?previous_pod_uid=pod-uid-old&previous_node_name=worker-1")
	if d3UnfencedReady["isolated"] != false || d3UnfencedReady["proof_type"] != "pod_name_reused" {
		t.Fatalf("expected changed Pod UID with unfenced old node rejected, got %v", d3UnfencedReady)
	}

	// 4. Mark old node worker-1 affirmatively fenced -> both replaced Pod UID and Pod 404 prove node_fenced.
	fk.nodes[0]["metadata"].(map[string]any)["annotations"] = map[string]any{"vm2api.org/node-fenced": "true"}
	d4ReusedFenced := queryIsolation("?previous_pod_uid=pod-uid-old&previous_node_name=worker-1")
	if d4ReusedFenced["isolated"] != true || d4ReusedFenced["proof_type"] != "node_fenced" {
		t.Fatalf("expected affirmatively fenced old node to prove isolation on replaced Pod, got %v", d4ReusedFenced)
	}
	delete(fk.pods, "vm2api/vm2api-crag-slot-01-0")
	d4AbsentFenced := queryIsolation("?previous_pod_uid=pod-uid-old&previous_node_name=worker-1")
	if d4AbsentFenced["isolated"] != true || d4AbsentFenced["proof_type"] != "node_fenced" {
		t.Fatalf("expected affirmatively fenced old node to prove isolation on absent Pod, got %v", d4AbsentFenced)
	}

	// 5. Same Pod UID affirmatively terminated by kubelet -> pod_terminated_and_detached.
	delete(fk.nodes[0]["metadata"].(map[string]any), "annotations")
	fk.pods["vm2api/vm2api-crag-slot-01-0"] = map[string]any{
		"metadata": map[string]any{"name": "vm2api-crag-slot-01-0", "uid": "pod-uid-old"},
		"spec":     map[string]any{"nodeName": "worker-1"},
		"status": map[string]any{
			"phase":             "Succeeded",
			"containerStatuses": []any{map[string]any{"state": map[string]any{"terminated": map[string]any{"exitCode": 0}}}},
		},
	}
	d5Terminated := queryIsolation("?previous_pod_uid=pod-uid-old&previous_node_name=worker-1")
	if d5Terminated["isolated"] != true || d5Terminated["proof_type"] != "pod_terminated_and_detached" {
		t.Fatalf("expected kubelet-confirmed terminated Pod to prove isolation, got %v", d5Terminated)
	}
}

func TestDispatchAuthHeaderStrippingSSEStreamingAndCancel(t *testing.T) {
	fk := newFakeKubeAPI(t)

	var upstreamHits atomic.Int32
	upstreamCancelled := make(chan struct{}, 1)
	var observedGateHeader atomic.Value
	var observedKernelToken atomic.Value

	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		upstreamHits.Add(1)
		observedGateHeader.Store(r.Header.Get(HeaderDispatchToken) + "|" + r.Header.Get(HeaderAdminToken))
		observedKernelToken.Store(r.Header.Get("X-Kin-Internal-Token"))
		if r.URL.Path == "/internal/v1/accounts/acc-1/messages" {
			w.Header().Set("Content-Type", "text/event-stream")
			w.WriteHeader(200)
			fl, _ := w.(http.Flusher)
			_, _ = io.WriteString(w, "data: {\"chunk\":1}\n\n")
			if fl != nil {
				fl.Flush()
			}
			select {
			case <-r.Context().Done():
				select {
				case upstreamCancelled <- struct{}{}:
				default:
				}
			case <-time.After(3 * time.Second):
			}
			return
		}
		w.WriteHeader(404)
	}))
	t.Cleanup(upstream.Close)
	upstreamHostPort := strings.TrimPrefix(upstream.URL, "http://")

	srv, addr := startTestGate(t, fk, func(_ context.Context, _, _, _ string) (string, error) {
		return upstreamHostPort, nil
	})
	client := pinnedClient(srv.CertSHA256())

	// 1. Reject admin token on dispatch route -> 401, 0 upstream hits.
	badReq, _ := http.NewRequest("POST", "https://"+addr+"/v1/dispatch/gemini/vm2api/shard-01/internal/v1/accounts/acc-1/messages", bytes.NewReader([]byte(`{}`)))
	badReq.Header.Set(HeaderDispatchToken, testAdminToken)
	badResp, err := client.Do(badReq)
	if err != nil {
		t.Fatalf("bad dispatch req: %v", err)
	}
	badResp.Body.Close()
	if badResp.StatusCode != http.StatusUnauthorized || upstreamHits.Load() != 0 {
		t.Fatalf("expected 401 and 0 upstream hits for admin token on dispatch route, got %d hits=%d", badResp.StatusCode, upstreamHits.Load())
	}

	// 2. Reject non-/internal/ subpath -> 403, 0 upstream hits.
	escReq, _ := http.NewRequest("POST", "https://"+addr+"/v1/dispatch/gemini/vm2api/shard-01/v1/messages", bytes.NewReader([]byte(`{}`)))
	escReq.Header.Set(HeaderDispatchToken, testDispatchToken)
	escResp, err := client.Do(escReq)
	if err != nil {
		t.Fatalf("non-internal subpath req: %v", err)
	}
	escResp.Body.Close()
	if escResp.StatusCode != http.StatusForbidden || upstreamHits.Load() != 0 {
		t.Fatalf("expected 403 and 0 hits for non-/internal/ path, got %d hits=%d", escResp.StatusCode, upstreamHits.Load())
	}

	// 3. Valid dispatch streams first SSE frame immediately, strips gate headers, forwards kernel token, and propagates cancel.
	reqCtx, cancelReq := context.WithCancel(context.Background())
	okReq, _ := http.NewRequestWithContext(reqCtx, "POST", "https://"+addr+"/v1/dispatch/gemini/vm2api/shard-01/internal/v1/accounts/acc-1/messages", bytes.NewReader([]byte(`{"text":"hi"}`)))
	okReq.Header.Set(HeaderDispatchToken, testDispatchToken)
	okReq.Header.Set(HeaderAdminToken, testAdminToken) // Must be stripped!
	okReq.Header.Set("X-Kin-Internal-Token", testKernelToken)

	resp, err := client.Do(okReq)
	if err != nil {
		t.Fatalf("valid SSE dispatch failed: %v", err)
	}
	if resp.StatusCode != 200 {
		t.Fatalf("expected 200 SSE response, got %d", resp.StatusCode)
	}
	line, err := bufio.NewReader(resp.Body).ReadString('\n')
	if err != nil || !strings.Contains(line, `"chunk":1`) {
		t.Fatalf("expected immediate first SSE chunk, got %q err=%v", line, err)
	}
	if got := observedGateHeader.Load().(string); got != "|" {
		t.Fatalf("gate tokens leaked to upstream kernel: %q", got)
	}
	if got := observedKernelToken.Load().(string); got != testKernelToken {
		t.Fatalf("kernel internal token not forwarded: %q", got)
	}

	// Cancel client stream -> upstream handler context must cancel promptly.
	cancelReq()
	resp.Body.Close()
	select {
	case <-upstreamCancelled:
	case <-time.After(2 * time.Second):
		t.Fatal("upstream SSE handler did not observe cancellation after client disconnect")
	}
}
