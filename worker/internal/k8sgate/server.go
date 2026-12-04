// Package k8sgate is the external-cluster single pinned-TLS 1.3 ingress gateway
// for vm2api Kubernetes clusters.
//
// Security boundaries:
//   - Mandatory TLS 1.3 with a persistent leaf certificate pinned by SHA-256 on
//     the control plane.
//   - Strict separation between `AdminToken` (`X-Kin-Gate-Admin-Token` for
//     `/v1/k8s/*` orchestration/Secret ops) and `DispatchToken`
//     (`X-Kin-Gate-Dispatch-Token` for `/v1/dispatch/*` inference streaming).
//     Both tokens MUST be distinct and >= 32 non-space characters.
//   - Namespace allowlist enforced before any K8S API call or backend dial.
//   - Dispatch path strictly constrained to `/internal/*` on managed workloads;
//     `X-Kin-Gate-*` headers are stripped before forwarding to the kernel.
package k8sgate

import (
	"bytes"
	"context"
	"crypto/sha256"
	"crypto/subtle"
	"crypto/tls"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/http/httputil"
	"net/url"
	"path"
	"path/filepath"
	"regexp"
	"strings"
	"time"
)

const (
	HeaderAdminToken    = "X-Kin-Gate-Admin-Token"
	HeaderDispatchToken = "X-Kin-Gate-Dispatch-Token"
	defaultMaxConns     = 512
	maxControlBodyBytes = 1024 * 1024
)

var (
	namespaceRe = regexp.MustCompile(`^[a-z0-9]([a-z0-9-]{0,61}[a-z0-9])?$`)
	logicalIDRe = regexp.MustCompile(`^[a-z0-9][a-z0-9-]{0,62}$`)
)

type Config struct {
	Listen             string            `json:"listen"`
	TLSDir             string            `json:"tls_dir"`
	ClusterID          string            `json:"cluster_id"`
	AllowedNamespaces  []string          `json:"allowed_namespaces"`
	ServiceDomain      string            `json:"service_domain,omitempty"`
	AdminToken         string            `json:"admin_token"`
	DispatchToken      string            `json:"dispatch_token"`
	KubeAPIURL         string            `json:"kube_api_url,omitempty"`
	KubeToken          string            `json:"kube_token,omitempty"`
	KubeTokenFile      string            `json:"kube_token_file,omitempty"`
	KubeCAFile         string            `json:"kube_ca_file,omitempty"`
	RequiredNodeLabels map[string]string `json:"required_node_labels,omitempty"`
	CRAGPort           int               `json:"crag_port,omitempty"`
	GeminiPort         int               `json:"gemini_port,omitempty"`
	ShutdownTimeoutSec int               `json:"shutdown_timeout_sec,omitempty"`

	// Optional overrides for unit tests (not deserialized from JSON).
	KubeHTTPClient    *http.Client                                                                      `json:"-"`
	DispatchTransport http.RoundTripper                                                                 `json:"-"`
	TargetResolver    func(ctx context.Context, ns, kind, targetID string) (hostPort string, err error) `json:"-"`
}

type Server struct {
	cfg           Config
	adminHash     [sha256.Size]byte
	dispatchHash  [sha256.Size]byte
	allowedNS     map[string]struct{}
	tlsCfg        *tls.Config
	certSHA256    string
	kube          *KubeClient
	dispatchTr    http.RoundTripper
	resolveTarget func(ctx context.Context, ns, kind, targetID string) (string, error)
}

func validateToken(name, val string) error {
	if len(val) < 32 || strings.ContainsAny(val, " \t\r\n") {
		return fmt.Errorf("%s must be at least 32 non-space characters", name)
	}
	return nil
}

func New(cfg Config) (*Server, error) {
	if strings.TrimSpace(cfg.Listen) == "" {
		return nil, errors.New("listen required")
	}
	if !filepath.IsAbs(cfg.TLSDir) {
		return nil, errors.New("tls_dir must be absolute")
	}
	if err := validateToken("admin_token", cfg.AdminToken); err != nil {
		return nil, err
	}
	if err := validateToken("dispatch_token", cfg.DispatchToken); err != nil {
		return nil, err
	}
	if cfg.AdminToken == cfg.DispatchToken {
		return nil, errors.New("admin_token and dispatch_token must be distinct")
	}
	if len(cfg.AllowedNamespaces) == 0 {
		return nil, errors.New("allowed_namespaces must contain at least one namespace")
	}
	allowed := make(map[string]struct{}, len(cfg.AllowedNamespaces))
	for _, ns := range cfg.AllowedNamespaces {
		clean := strings.TrimSpace(ns)
		if !namespaceRe.MatchString(clean) {
			return nil, fmt.Errorf("invalid allowed namespace: %q", ns)
		}
		allowed[clean] = struct{}{}
	}
	cert, fingerprint, err := loadOrCreateCert(cfg.TLSDir)
	if err != nil {
		return nil, fmt.Errorf("tls: %w", err)
	}
	kube, err := NewKubeClient(KubeClientConfig{
		APIURL:             cfg.KubeAPIURL,
		Token:              cfg.KubeToken,
		TokenFile:          cfg.KubeTokenFile,
		CAFile:             cfg.KubeCAFile,
		HTTPClient:         cfg.KubeHTTPClient,
		ClusterID:          cfg.ClusterID,
		ServiceDomain:      cfg.ServiceDomain,
		CRAGPort:           cfg.CRAGPort,
		GeminiPort:         cfg.GeminiPort,
		RequiredNodeLabels: cfg.RequiredNodeLabels,
	})
	if err != nil {
		return nil, fmt.Errorf("kube client: %w", err)
	}
	dTr := cfg.DispatchTransport
	if dTr == nil {
		dTr = &http.Transport{
			DialContext: (&net.Dialer{
				Timeout:   5 * time.Second,
				KeepAlive: 30 * time.Second,
			}).DialContext,
			DisableCompression: true,
			MaxIdleConns:       64,
			IdleConnTimeout:    30 * time.Second,
		}
	}
	resolver := cfg.TargetResolver
	if resolver == nil {
		resolver = kube.ResolveDispatchEndpoint
	}
	return &Server{
		cfg:          cfg,
		adminHash:    sha256.Sum256([]byte(cfg.AdminToken)),
		dispatchHash: sha256.Sum256([]byte(cfg.DispatchToken)),
		allowedNS:    allowed,
		tlsCfg: &tls.Config{
			Certificates: []tls.Certificate{cert},
			MinVersion:   tls.VersionTLS13,
		},
		certSHA256:    fingerprint,
		kube:          kube,
		dispatchTr:    dTr,
		resolveTarget: resolver,
	}, nil
}

func (s *Server) TLSConfig() *tls.Config { return s.tlsCfg }
func (s *Server) CertSHA256() string     { return s.certSHA256 }

func (s *Server) Serve(ctx context.Context) error {
	lc := net.ListenConfig{KeepAlive: 30 * time.Second}
	ln, err := lc.Listen(ctx, "tcp", s.cfg.Listen)
	if err != nil {
		return err
	}
	return s.ServeListener(ctx, tls.NewListener(ln, s.tlsCfg))
}

func (s *Server) ServeListener(ctx context.Context, ln net.Listener) error {
	srv := &http.Server{
		Handler:           s.Handler(),
		ReadHeaderTimeout: 10 * time.Second,
		IdleTimeout:       60 * time.Second,
	}
	errCh := make(chan error, 1)
	go func() {
		err := srv.Serve(ln)
		if errors.Is(err, http.ErrServerClosed) {
			errCh <- nil
			return
		}
		errCh <- err
	}()
	select {
	case err := <-errCh:
		return err
	case <-ctx.Done():
		drainSec := s.cfg.ShutdownTimeoutSec
		if drainSec <= 0 {
			drainSec = 30
		}
		shutCtx, cancel := context.WithTimeout(context.Background(), time.Duration(drainSec)*time.Second)
		defer cancel()
		_ = srv.Shutdown(shutCtx)
		return <-errCh
	}
}

func (s *Server) Handler() http.Handler {
	return http.HandlerFunc(s.serveHTTP)
}

func matchHash(provided string, expected [sha256.Size]byte) bool {
	if provided == "" {
		return false
	}
	sum := sha256.Sum256([]byte(provided))
	return subtle.ConstantTimeCompare(sum[:], expected[:]) == 1
}

func (s *Server) namespaceAllowed(ns string) bool {
	if !namespaceRe.MatchString(ns) {
		return false
	}
	_, ok := s.allowedNS[ns]
	return ok
}

func (s *Server) serveHTTP(w http.ResponseWriter, r *http.Request) {
	p := r.URL.Path
	switch {
	case strings.HasPrefix(p, "/v1/k8s/"):
		s.handleAdmin(w, r)
	case strings.HasPrefix(p, "/v1/dispatch/"):
		s.handleDispatch(w, r)
	default:
		writeErr(w, http.StatusNotFound, "not_found", "route not found")
	}
}

func (s *Server) handleAdmin(w http.ResponseWriter, r *http.Request) {
	// Strict auth check BEFORE any K8S API call.
	if !matchHash(r.Header.Get(HeaderAdminToken), s.adminHash) {
		writeErr(w, http.StatusUnauthorized, "unauthorized", "invalid gate admin token")
		return
	}

	p := r.URL.Path
	if p == "/v1/k8s/health" && r.Method == http.MethodGet {
		data, err := s.kube.Health(r.Context())
		if err != nil {
			writeErr(w, http.StatusBadGateway, "kube_unavailable", err.Error())
			return
		}
		writeOK(w, http.StatusOK, data)
		return
	}
	if p == "/v1/k8s/nodes/preflight" && r.Method == http.MethodGet {
		data, err := s.kube.PreflightNodes(r.Context())
		if err != nil {
			writeErr(w, http.StatusBadGateway, "kube_api_error", err.Error())
			return
		}
		writeOK(w, http.StatusOK, data)
		return
	}

	rest := strings.TrimPrefix(p, "/v1/k8s/namespaces/")
	if rest == p {
		writeErr(w, http.StatusNotFound, "not_found", "unknown admin route")
		return
	}
	parts := strings.Split(rest, "/")
	if len(parts) < 2 {
		writeErr(w, http.StatusNotFound, "not_found", "unknown namespace route")
		return
	}
	ns := parts[0]
	if !s.namespaceAllowed(ns) {
		writeErr(w, http.StatusForbidden, "namespace_forbidden", fmt.Sprintf("namespace %q is outside gate allowlist", ns))
		return
	}

	resource := parts[1]
	switch resource {
	case "workloads":
		if len(parts) == 2 && r.Method == http.MethodGet {
			data, err := s.kube.ListWorkloads(r.Context(), ns)
			if err != nil {
				writeErr(w, http.StatusBadGateway, "kube_api_error", err.Error())
				return
			}
			writeOK(w, http.StatusOK, data)
			return
		}
	case "crag-slots", "gemini-shards":
		kind := "crag-slot"
		defaultPort := s.kube.cragPort
		if resource == "gemini-shards" {
			kind = "gemini-shard"
			defaultPort = s.kube.geminiPort
		}
		if len(parts) < 3 || !logicalIDRe.MatchString(parts[2]) {
			writeErr(w, http.StatusBadRequest, "invalid_logical_id", "invalid workload logical id")
			return
		}
		targetID := parts[2]
		action := ""
		if len(parts) == 4 {
			action = parts[3]
		} else if len(parts) > 4 {
			writeErr(w, http.StatusNotFound, "not_found", "unknown workload route")
			return
		}
		switch {
		case action == "reconcile" && r.Method == http.MethodPost:
			var spec ReconcileSpec
			if err := decodeJSONBody(r, &spec); err != nil {
				writeErr(w, http.StatusBadRequest, "invalid_json", err.Error())
				return
			}
			data, status, code, err := s.kube.ReconcileWorkload(r.Context(), ns, kind, targetID, spec)
			if err != nil {
				writeErr(w, status, code, err.Error())
				return
			}
			writeOK(w, http.StatusOK, data)
			return
		case action == "status" && r.Method == http.MethodGet:
			data, err := s.kube.WorkloadStatus(r.Context(), ns, kind, targetID, defaultPort)
			if err != nil {
				writeErr(w, http.StatusBadGateway, "kube_api_error", err.Error())
				return
			}
			writeOK(w, http.StatusOK, data)
			return
		case action == "drain" && r.Method == http.MethodPost:
			data, err := s.kube.DrainWorkload(r.Context(), ns, kind, targetID)
			if err != nil {
				writeErr(w, http.StatusBadGateway, "kube_api_error", err.Error())
				return
			}
			writeOK(w, http.StatusOK, data)
			return
		case action == "" && r.Method == http.MethodDelete:
			data, err := s.kube.DeleteWorkload(r.Context(), ns, kind, targetID)
			if err != nil {
				writeErr(w, http.StatusBadGateway, "kube_api_error", err.Error())
				return
			}
			writeOK(w, http.StatusOK, data)
			return
		}
	case "secrets":
		if len(parts) != 4 {
			writeErr(w, http.StatusNotFound, "not_found", "unknown secret route")
			return
		}
		kind, targetID := parts[2], parts[3]
		if (kind != "crag-slot" && kind != "gemini-shard") || !logicalIDRe.MatchString(targetID) {
			writeErr(w, http.StatusBadRequest, "invalid_secret_target", "invalid secret kind or target id")
			return
		}
		switch r.Method {
		case http.MethodPut:
			var body struct {
				StringData map[string]string `json:"string_data"`
				Data       map[string]string `json:"data"`
			}
			if err := decodeJSONBody(r, &body); err != nil {
				writeErr(w, http.StatusBadRequest, "invalid_json", err.Error())
				return
			}
			src := body.StringData
			if len(src) == 0 {
				src = body.Data
			}
			data, err := s.kube.SyncSecret(r.Context(), ns, kind, targetID, src)
			if err != nil {
				writeErr(w, http.StatusBadGateway, "kube_api_error", err.Error())
				return
			}
			writeOK(w, http.StatusOK, data)
			return
		case http.MethodGet:
			data, err := s.kube.GetSecretMeta(r.Context(), ns, kind, targetID)
			if err != nil {
				writeErr(w, http.StatusBadGateway, "kube_api_error", err.Error())
				return
			}
			writeOK(w, http.StatusOK, data)
			return
		case http.MethodDelete:
			data, err := s.kube.DeleteSecret(r.Context(), ns, kind, targetID)
			if err != nil {
				writeErr(w, http.StatusBadGateway, "kube_api_error", err.Error())
				return
			}
			writeOK(w, http.StatusOK, data)
			return
		}
	case "isolation":
		if len(parts) == 4 && r.Method == http.MethodGet {
			kind, targetID := parts[2], parts[3]
			if (kind != "crag-slot" && kind != "gemini-shard") || !logicalIDRe.MatchString(targetID) {
				writeErr(w, http.StatusBadRequest, "invalid_isolation_target", "invalid isolation kind or target id")
				return
			}
			prevUID := r.URL.Query().Get("previous_pod_uid")
			prevNode := r.URL.Query().Get("previous_node_name")
			data, err := s.kube.CheckIsolationProof(r.Context(), ns, kind, targetID, prevUID, prevNode)
			if err != nil {
				writeErr(w, http.StatusBadGateway, "kube_api_error", err.Error())
				return
			}
			writeOK(w, http.StatusOK, data)
			return
		}
	}

	writeErr(w, http.StatusNotFound, "not_found", "route not found")
}

func (s *Server) handleDispatch(w http.ResponseWriter, r *http.Request) {
	// Strict data-plane token check BEFORE any target resolution or upstream dial.
	if !matchHash(r.Header.Get(HeaderDispatchToken), s.dispatchHash) {
		writeErr(w, http.StatusUnauthorized, "unauthorized", "invalid gate dispatch token")
		return
	}

	// Expected path: /v1/dispatch/{crag|gemini}/{ns}/{targetId}/{subpath...}
	rest := strings.TrimPrefix(r.URL.Path, "/v1/dispatch/")
	parts := strings.SplitN(rest, "/", 4)
	if len(parts) < 4 {
		writeErr(w, http.StatusBadRequest, "invalid_dispatch_path", "dispatch path must specify kind, namespace, target, and subpath")
		return
	}
	kind, ns, targetID, rawSubpath := parts[0], parts[1], parts[2], "/"+parts[3]
	if kind != "crag" && kind != "gemini" {
		writeErr(w, http.StatusBadRequest, "invalid_dispatch_kind", "dispatch kind must be crag or gemini")
		return
	}
	if !s.namespaceAllowed(ns) {
		writeErr(w, http.StatusForbidden, "namespace_forbidden", fmt.Sprintf("namespace %q is outside gate allowlist", ns))
		return
	}
	if !logicalIDRe.MatchString(targetID) {
		writeErr(w, http.StatusBadRequest, "invalid_target_id", "invalid dispatch target id")
		return
	}
	cleanSubpath := path.Clean(rawSubpath)
	if !strings.HasPrefix(cleanSubpath, "/internal/") || strings.Contains(rawSubpath, "..") {
		writeErr(w, http.StatusForbidden, "forbidden_subpath", "dispatch subpath must stay under /internal/")
		return
	}

	hostPort, err := s.resolveTarget(r.Context(), ns, kind, targetID)
	if err != nil {
		if errors.Is(err, errWorkloadNotFound) {
			writeErr(w, http.StatusNotFound, "workload_not_found", err.Error())
			return
		}
		if errors.Is(err, errWorkloadUnmanaged) {
			writeErr(w, http.StatusForbidden, "workload_unmanaged", err.Error())
			return
		}
		writeErr(w, http.StatusBadGateway, "target_resolve_failed", err.Error())
		return
	}

	targetURL := &url.URL{
		Scheme: "http",
		Host:   hostPort,
	}
	proxy := &httputil.ReverseProxy{
		Transport:     s.dispatchTr,
		FlushInterval: -1, // Immediate flush for SSE streaming.
		Rewrite: func(pr *httputil.ProxyRequest) {
			pr.SetURL(targetURL)
			pr.Out.URL.Path = cleanSubpath
			pr.Out.URL.RawPath = ""
			pr.Out.URL.RawQuery = r.URL.RawQuery
			pr.Out.Host = hostPort
			// Strip all Gate control/dispatch credentials so kernels never observe them.
			for k := range pr.Out.Header {
				if strings.HasPrefix(strings.ToLower(k), "x-kin-gate-") {
					pr.Out.Header.Del(k)
				}
			}
		},
		ErrorHandler: func(rw http.ResponseWriter, req *http.Request, perr error) {
			if req.Context().Err() != nil {
				return
			}
			writeErr(rw, http.StatusBadGateway, "dispatch_upstream_error", perr.Error())
		},
	}
	proxy.ServeHTTP(w, r)
}

func decodeJSONBody(r *http.Request, dst any) error {
	if r.Body == nil {
		return nil
	}
	raw, err := io.ReadAll(io.LimitReader(r.Body, maxControlBodyBytes+1))
	if err != nil {
		return err
	}
	if len(raw) > maxControlBodyBytes {
		return errors.New("request body too large")
	}
	if len(bytes.TrimSpace(raw)) == 0 {
		return nil
	}
	return json.Unmarshal(raw, dst)
}

func writeOK(w http.ResponseWriter, status int, data any) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(map[string]any{
		"ok":   true,
		"data": data,
	})
}

func writeErr(w http.ResponseWriter, status int, code, message string) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(map[string]any{
		"ok": false,
		"error": map[string]any{
			"code":    code,
			"message": message,
		},
	})
}
