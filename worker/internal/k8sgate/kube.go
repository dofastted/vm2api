package k8sgate

import (
	"bytes"
	"context"
	"crypto/sha256"
	"crypto/tls"
	"crypto/x509"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"sort"
	"strconv"
	"strings"
	"time"
)

const (
	defaultInClusterTokenPath = "/var/run/secrets/kubernetes.io/serviceaccount/token"
	defaultInClusterCAPath    = "/var/run/secrets/kubernetes.io/serviceaccount/ca.crt"
	maxKubeRespBytes          = 4 * 1024 * 1024
)

var defaultRequiredNodeLabels = map[string]string{
	"vm2api.org/crag-sandbox-verified": "true",
	"vm2api.org/egress-isolated":       "true",
}

// KubeClient talks directly to the cluster-local Kubernetes API Server using
// stdlib net/http + namespace-scoped ServiceAccount credentials.
type KubeClient struct {
	baseURL       string
	token         string
	tokenFile     string
	httpClient    *http.Client
	clusterID     string
	serviceDomain string
	cragPort      int
	geminiPort    int
	requiredNodes map[string]string
}

type KubeClientConfig struct {
	APIURL             string
	Token              string
	TokenFile          string
	CAFile             string
	HTTPClient         *http.Client
	ClusterID          string
	ServiceDomain      string
	CRAGPort           int
	GeminiPort         int
	RequiredNodeLabels map[string]string
}

func NewKubeClient(cfg KubeClientConfig) (*KubeClient, error) {
	apiURL := strings.TrimRight(strings.TrimSpace(cfg.APIURL), "/")
	if apiURL == "" {
		host := os.Getenv("KUBERNETES_SERVICE_HOST")
		port := os.Getenv("KUBERNETES_SERVICE_PORT")
		if host != "" && port != "" {
			apiURL = "https://" + net.JoinHostPort(strings.Trim(host, "[]"), port)
		}
	}
	if apiURL == "" {
		return nil, errors.New("kube_api_url or KUBERNETES_SERVICE_HOST/PORT is required")
	}

	httpClient := cfg.HTTPClient
	if httpClient == nil {
		tlsCfg := &tls.Config{MinVersion: tls.VersionTLS12}
		caPath := strings.TrimSpace(cfg.CAFile)
		if caPath == "" && strings.HasPrefix(apiURL, "https://") {
			if _, err := os.Stat(defaultInClusterCAPath); err == nil {
				caPath = defaultInClusterCAPath
			}
		}
		if caPath != "" {
			pemBytes, err := os.ReadFile(caPath)
			if err != nil {
				return nil, fmt.Errorf("read kube CA %s: %w", caPath, err)
			}
			pool := x509.NewCertPool()
			if !pool.AppendCertsFromPEM(pemBytes) {
				return nil, fmt.Errorf("parse kube CA %s: no certificates found", caPath)
			}
			tlsCfg.RootCAs = pool
		}
		httpClient = &http.Client{
			Timeout: 15 * time.Second,
			Transport: &http.Transport{
				TLSClientConfig: tlsCfg,
			},
		}
	}

	tokenFile := strings.TrimSpace(cfg.TokenFile)
	if cfg.Token == "" && tokenFile == "" {
		if _, err := os.Stat(defaultInClusterTokenPath); err == nil {
			tokenFile = defaultInClusterTokenPath
		}
	}
	sd := strings.TrimSpace(cfg.ServiceDomain)
	if sd == "" {
		sd = "cluster.local"
	}
	cragPort := cfg.CRAGPort
	if cragPort <= 0 {
		cragPort = 17880
	}
	geminiPort := cfg.GeminiPort
	if geminiPort <= 0 {
		geminiPort = 17890
	}
	reqLabels := make(map[string]string, len(defaultRequiredNodeLabels)+len(cfg.RequiredNodeLabels))
	for k, v := range defaultRequiredNodeLabels {
		reqLabels[k] = v
	}
	for k, v := range cfg.RequiredNodeLabels {
		if strings.TrimSpace(k) != "" {
			reqLabels[k] = v
		}
	}

	return &KubeClient{
		baseURL:       apiURL,
		token:         strings.TrimSpace(cfg.Token),
		tokenFile:     tokenFile,
		httpClient:    httpClient,
		clusterID:     cfg.ClusterID,
		serviceDomain: sd,
		cragPort:      cragPort,
		geminiPort:    geminiPort,
		requiredNodes: reqLabels,
	}, nil
}

func (k *KubeClient) bearerToken() (string, error) {
	if k.token != "" {
		return k.token, nil
	}
	if k.tokenFile == "" {
		return "", nil
	}
	raw, err := os.ReadFile(k.tokenFile)
	if err != nil {
		return "", err
	}
	return strings.TrimSpace(string(raw)), nil
}

type kubeResponse struct {
	Status int
	Body   map[string]any
	Raw    string
}

func (k *KubeClient) doJSON(ctx context.Context, method, path string, body any) (*kubeResponse, error) {
	var bodyReader io.Reader
	if body != nil {
		buf, err := json.Marshal(body)
		if err != nil {
			return nil, err
		}
		bodyReader = bytes.NewReader(buf)
	}
	req, err := http.NewRequestWithContext(ctx, method, k.baseURL+path, bodyReader)
	if err != nil {
		return nil, err
	}
	req.Header.Set("Accept", "application/json")
	if body != nil {
		if method == http.MethodPatch {
			req.Header.Set("Content-Type", "application/merge-patch+json")
		} else {
			req.Header.Set("Content-Type", "application/json")
		}
	}
	tok, err := k.bearerToken()
	if err != nil {
		return nil, fmt.Errorf("kube token: %w", err)
	}
	if tok != "" {
		req.Header.Set("Authorization", "Bearer "+tok)
	}
	resp, err := k.httpClient.Do(req)
	if err != nil {
		return nil, err
	}
	defer resp.Body.Close()
	rawBytes, err := io.ReadAll(io.LimitReader(resp.Body, maxKubeRespBytes))
	if err != nil {
		return nil, err
	}
	out := &kubeResponse{
		Status: resp.StatusCode,
		Raw:    string(rawBytes),
	}
	if len(rawBytes) > 0 {
		var m map[string]any
		if json.Unmarshal(rawBytes, &m) == nil {
			out.Body = m
		}
	}
	return out, nil
}

func (k *KubeClient) Health(ctx context.Context) (map[string]any, error) {
	res, err := k.doJSON(ctx, http.MethodGet, "/version", nil)
	if err != nil {
		return nil, err
	}
	if res.Status < 200 || res.Status >= 300 {
		return nil, fmt.Errorf("kube API health failed (%d)", res.Status)
	}
	return map[string]any{
		"ok":         true,
		"cluster_id": k.clusterID,
		"gitVersion": strField(res.Body, "gitVersion"),
	}, nil
}

func (k *KubeClient) PreflightNodes(ctx context.Context) (map[string]any, error) {
	res, err := k.doJSON(ctx, http.MethodGet, "/api/v1/nodes", nil)
	if err != nil {
		return nil, err
	}
	if res.Status < 200 || res.Status >= 300 {
		return nil, fmt.Errorf("list nodes failed (%d)", res.Status)
	}
	items, _ := res.Body["items"].([]any)
	verified := make([]map[string]any, 0)
	rejected := make([]map[string]any, 0)
	for _, raw := range items {
		node, _ := raw.(map[string]any)
		meta, _ := node["metadata"].(map[string]any)
		spec, _ := node["spec"].(map[string]any)
		status, _ := node["status"].(map[string]any)
		name := strField(meta, "name")
		labels := strMap(meta["labels"])
		unsched, _ := spec["unschedulable"].(bool)
		ready := nodeReadyStatus(status) == "True"

		reasons := make([]string, 0)
		if unsched {
			reasons = append(reasons, "node_unschedulable")
		}
		if !ready {
			reasons = append(reasons, "node_not_ready")
		}
		for rk, rv := range k.requiredNodes {
			if labels[rk] != rv {
				reasons = append(reasons, fmt.Sprintf("missing_label:%s=%s", rk, rv))
			}
		}
		sort.Strings(reasons)
		if len(reasons) == 0 {
			verified = append(verified, map[string]any{"name": name, "labels": labels})
		} else {
			rejected = append(rejected, map[string]any{"name": name, "reasons": reasons})
		}
	}
	ok := len(verified) > 0
	reason := ""
	if !ok {
		if len(items) == 0 {
			reason = "no_worker_nodes_found"
		} else {
			reason = "no_nodes_meet_dedicated_worker_security_baseline"
		}
	}
	out := map[string]any{
		"ok":                   ok,
		"required_labels":      k.requiredNodes,
		"verified_nodes":       verified,
		"rejected_nodes":       rejected,
		"unschedulable_reason": nil,
	}
	if reason != "" {
		out["unschedulable_reason"] = reason
	}
	return out, nil
}

func (k *KubeClient) ListWorkloads(ctx context.Context, ns string) (map[string]any, error) {
	q := url.QueryEscape("app.kubernetes.io/managed-by=vm2api")
	res, err := k.doJSON(ctx, http.MethodGet, fmt.Sprintf("/apis/apps/v1/namespaces/%s/statefulsets?labelSelector=%s", ns, q), nil)
	if err != nil {
		return nil, err
	}
	if res.Status < 200 || res.Status >= 300 {
		return nil, fmt.Errorf("list statefulsets failed (%d)", res.Status)
	}
	items, _ := res.Body["items"].([]any)
	out := make([]map[string]any, 0, len(items))
	for _, raw := range items {
		sts, _ := raw.(map[string]any)
		meta, _ := sts["metadata"].(map[string]any)
		spec, _ := sts["spec"].(map[string]any)
		status, _ := sts["status"].(map[string]any)
		labels := strMap(meta["labels"])
		out = append(out, map[string]any{
			"name":           strField(meta, "name"),
			"namespace":      strField(meta, "namespace"),
			"kind":           labels["vm2api.org/kind"],
			"logical_id":     labels["vm2api.org/logical-id"],
			"replicas":       intField(spec, "replicas"),
			"ready_replicas": intField(status, "readyReplicas"),
		})
	}
	return map[string]any{"items": out}, nil
}

type ReconcileSpec struct {
	Image                   string            `json:"image"`
	Port                    int               `json:"port"`
	NodeSelector            map[string]string `json:"node_selector"`
	LicenseSecretName       string            `json:"license_secret_name"`
	TerminationGraceSeconds int               `json:"termination_grace_seconds"`
	RequireVerifiedNodes    *bool             `json:"require_verified_nodes"`
	EndpointHost            string            `json:"endpoint_host"`
}

func workloadNameFor(kind, logicalID string) string {
	if kind == "gemini-shard" {
		return "vm2api-gemini-" + logicalID
	}
	return "vm2api-crag-" + logicalID
}

func (k *KubeClient) ReconcileWorkload(ctx context.Context, ns, kind, logicalID string, spec ReconcileSpec) (map[string]any, int, string, error) {
	requireVerified := true
	if spec.RequireVerifiedNodes != nil {
		requireVerified = *spec.RequireVerifiedNodes
	}
	if requireVerified {
		pf, err := k.PreflightNodes(ctx)
		if err != nil {
			return nil, http.StatusBadGateway, "kube_api_error", err
		}
		if ok, _ := pf["ok"].(bool); !ok {
			reason, _ := pf["unschedulable_reason"].(string)
			if reason == "" {
				reason = "no verified dedicated worker nodes available"
			}
			return pf, http.StatusConflict, "node_baseline_unverified", errors.New(reason)
		}
	}

	wName := workloadNameFor(kind, logicalID)
	sName := wName
	port := spec.Port
	if port <= 0 {
		if kind == "gemini-shard" {
			port = k.geminiPort
		} else {
			port = k.cragPort
		}
	}
	image := strings.TrimSpace(spec.Image)
	if image == "" {
		if kind == "gemini-shard" {
			image = "ghcr.io/dofastted/vm2api-craggemini:latest"
		} else {
			image = "ghcr.io/dofastted/vm2api-crag-v2:latest"
		}
	}
	secretName := strings.TrimSpace(spec.LicenseSecretName)
	if secretName == "" {
		secretName = wName + "-secret"
	}
	grace := spec.TerminationGraceSeconds
	if grace <= 0 {
		grace = 120
	}
	readinessPath := "/healthz"
	if kind == "gemini-shard" {
		readinessPath = "/readyz"
	}

	nodeSelector := make(map[string]string, len(k.requiredNodes)+len(spec.NodeSelector))
	for lk, lv := range k.requiredNodes {
		nodeSelector[lk] = lv
	}
	for lk, lv := range spec.NodeSelector {
		if strings.TrimSpace(lk) != "" {
			nodeSelector[lk] = lv
		}
	}

	labels := map[string]any{
		"app.kubernetes.io/managed-by": "vm2api",
		"vm2api.org/cluster-id":        k.clusterID,
		"vm2api.org/kind":              kind,
		"vm2api.org/logical-id":        logicalID,
		"vm2api.org/workload":          wName,
	}

	svcBody := map[string]any{
		"apiVersion": "v1",
		"kind":       "Service",
		"metadata": map[string]any{
			"name":      sName,
			"namespace": ns,
			"labels":    labels,
		},
		"spec": map[string]any{
			"clusterIP":                "None",
			"publishNotReadyAddresses": false,
			"selector":                 map[string]any{"vm2api.org/workload": wName},
			"ports":                    []any{map[string]any{"name": "http", "port": port, "targetPort": port}},
		},
	}
	existingSvc, err := k.doJSON(ctx, http.MethodGet, fmt.Sprintf("/api/v1/namespaces/%s/services/%s", ns, sName), nil)
	if err != nil {
		return nil, http.StatusBadGateway, "kube_api_error", err
	}
	if existingSvc.Status == http.StatusNotFound {
		cr, cerr := k.doJSON(ctx, http.MethodPost, fmt.Sprintf("/api/v1/namespaces/%s/services", ns), svcBody)
		if cerr != nil || cr.Status < 200 || cr.Status >= 300 {
			if cerr == nil {
				cerr = fmt.Errorf("create service failed (%d)", cr.Status)
			}
			return nil, http.StatusBadGateway, "kube_api_error", cerr
		}
	}

	// Non-privileged Pod template (D6: never privileged, never mounts SA token).
	stsBody := map[string]any{
		"apiVersion": "apps/v1",
		"kind":       "StatefulSet",
		"metadata": map[string]any{
			"name":      wName,
			"namespace": ns,
			"labels":    labels,
		},
		"spec": map[string]any{
			"serviceName":         sName,
			"replicas":            1,
			"podManagementPolicy": "OrderedReady",
			"selector":            map[string]any{"matchLabels": map[string]any{"vm2api.org/workload": wName}},
			"template": map[string]any{
				"metadata": map[string]any{"labels": labels},
				"spec": map[string]any{
					"automountServiceAccountToken":  false,
					"terminationGracePeriodSeconds": grace,
					"nodeSelector":                  nodeSelector,
					"securityContext": map[string]any{
						"runAsNonRoot": true,
						"runAsUser":    1000,
						"runAsGroup":   1000,
						"fsGroup":      1000,
					},
					"containers": []any{
						map[string]any{
							"name":  kind,
							"image": image,
							"securityContext": map[string]any{
								"privileged":               false,
								"allowPrivilegeEscalation": false,
								"capabilities":             map[string]any{"drop": []string{"ALL"}},
							},
							"ports": []any{map[string]any{"name": "http", "containerPort": port}},
							"readinessProbe": map[string]any{
								"httpGet":             map[string]any{"path": readinessPath, "port": port},
								"initialDelaySeconds": 2,
								"periodSeconds":       5,
							},
						},
					},
					"volumes": []any{
						map[string]any{
							"name":   "secret-source",
							"secret": map[string]any{"secretName": secretName, "optional": true},
						},
					},
				},
			},
		},
	}

	existingSts, err := k.doJSON(ctx, http.MethodGet, fmt.Sprintf("/apis/apps/v1/namespaces/%s/statefulsets/%s", ns, wName), nil)
	if err != nil {
		return nil, http.StatusBadGateway, "kube_api_error", err
	}
	created := false
	updated := false
	if existingSts.Status == http.StatusNotFound {
		cr, cerr := k.doJSON(ctx, http.MethodPost, fmt.Sprintf("/apis/apps/v1/namespaces/%s/statefulsets", ns), stsBody)
		if cerr != nil || cr.Status < 200 || cr.Status >= 300 {
			if cerr == nil {
				cerr = fmt.Errorf("create statefulset failed (%d)", cr.Status)
			}
			return nil, http.StatusBadGateway, "kube_api_error", cerr
		}
		created = true
	} else {
		ur, uerr := k.doJSON(ctx, http.MethodPut, fmt.Sprintf("/apis/apps/v1/namespaces/%s/statefulsets/%s", ns, wName), stsBody)
		if uerr != nil || ur.Status < 200 || ur.Status >= 300 {
			if uerr == nil {
				uerr = fmt.Errorf("update statefulset failed (%d)", ur.Status)
			}
			return nil, http.StatusBadGateway, "kube_api_error", uerr
		}
		updated = true
	}

	st, _ := k.WorkloadStatus(ctx, ns, kind, logicalID, port)
	endpointHost := strings.TrimSpace(spec.EndpointHost)
	if endpointHost == "" {
		if h, _ := st["endpoint_host"].(string); h != "" {
			endpointHost = h
		} else {
			endpointHost = fmt.Sprintf("%s-0.%s.%s.svc.%s", wName, sName, ns, k.serviceDomain)
		}
	}
	return map[string]any{
		"created":       created,
		"updated":       updated,
		"workload_name": wName,
		"service_name":  sName,
		"pod_name":      fmt.Sprintf("%s-0", wName),
		"pod_uid":       st["pod_uid"],
		"node_name":     st["node_name"],
		"ready":         st["ready"],
		"endpoint_host": endpointHost,
		"endpoint_port": port,
	}, http.StatusOK, "", nil
}

func (k *KubeClient) WorkloadStatus(ctx context.Context, ns, kind, logicalID string, defaultPort int) (map[string]any, error) {
	wName := workloadNameFor(kind, logicalID)
	podName := wName + "-0"
	res, err := k.doJSON(ctx, http.MethodGet, fmt.Sprintf("/api/v1/namespaces/%s/pods/%s", ns, podName), nil)
	if err != nil {
		return nil, err
	}
	if res.Status == http.StatusNotFound {
		return map[string]any{
			"exists":        false,
			"workload_name": wName,
			"pod_name":      podName,
			"pod_uid":       nil,
			"node_name":     nil,
			"ready":         false,
			"endpoint_host": fmt.Sprintf("%s.%s.%s.svc.%s", podName, wName, ns, k.serviceDomain),
			"endpoint_port": defaultPort,
		}, nil
	}
	if res.Status < 200 || res.Status >= 300 {
		return nil, fmt.Errorf("get pod failed (%d)", res.Status)
	}
	meta, _ := res.Body["metadata"].(map[string]any)
	spec, _ := res.Body["spec"].(map[string]any)
	status, _ := res.Body["status"].(map[string]any)
	podIP := strField(status, "podIP")
	endpointHost := podIP
	if endpointHost == "" {
		endpointHost = fmt.Sprintf("%s.%s.%s.svc.%s", podName, wName, ns, k.serviceDomain)
	}
	return map[string]any{
		"exists":        true,
		"workload_name": wName,
		"pod_name":      podName,
		"pod_uid":       strField(meta, "uid"),
		"node_name":     strField(spec, "nodeName"),
		"phase":         strField(status, "phase"),
		"ready":         podReady(status),
		"endpoint_host": endpointHost,
		"endpoint_port": defaultPort,
	}, nil
}

func (k *KubeClient) DrainWorkload(ctx context.Context, ns, kind, logicalID string) (map[string]any, error) {
	wName := workloadNameFor(kind, logicalID)
	patch := map[string]any{"spec": map[string]any{"replicas": 0}}
	res, err := k.doJSON(ctx, http.MethodPatch, fmt.Sprintf("/apis/apps/v1/namespaces/%s/statefulsets/%s", ns, wName), patch)
	if err != nil {
		return nil, err
	}
	if res.Status == http.StatusNotFound {
		return map[string]any{"drained": true, "workload_name": wName, "absent": true}, nil
	}
	if res.Status < 200 || res.Status >= 300 {
		return nil, fmt.Errorf("drain statefulset failed (%d)", res.Status)
	}
	return map[string]any{"drained": true, "workload_name": wName, "replicas": 0}, nil
}

func (k *KubeClient) DeleteWorkload(ctx context.Context, ns, kind, logicalID string) (map[string]any, error) {
	wName := workloadNameFor(kind, logicalID)
	res, err := k.doJSON(ctx, http.MethodDelete, fmt.Sprintf("/apis/apps/v1/namespaces/%s/statefulsets/%s", ns, wName), nil)
	if err != nil {
		return nil, err
	}
	if res.Status != http.StatusNotFound && (res.Status < 200 || res.Status >= 300) {
		return nil, fmt.Errorf("delete statefulset failed (%d)", res.Status)
	}
	_, _ = k.doJSON(ctx, http.MethodDelete, fmt.Sprintf("/api/v1/namespaces/%s/services/%s", ns, wName), nil)
	return map[string]any{"deleted": true, "workload_name": wName}, nil
}

func secretNameFor(kind, targetID string) string {
	if kind == "gemini-shard" {
		return "vm2api-gemini-shard-" + targetID
	}
	return "vm2api-crag-slot-" + targetID
}

// SyncSecret writes a managed Secret and returns ONLY metadata + digest (NEVER secret plaintext!).
func (k *KubeClient) SyncSecret(ctx context.Context, ns, kind, targetID string, stringData map[string]string) (map[string]any, error) {
	sName := secretNameFor(kind, targetID)
	dataMap := make(map[string]string, len(stringData))
	keys := make([]string, 0, len(stringData))
	for dk, dv := range stringData {
		dataMap[dk] = base64.StdEncoding.EncodeToString([]byte(dv))
		keys = append(keys, dk)
	}
	sort.Strings(keys)
	secretBody := map[string]any{
		"apiVersion": "v1",
		"kind":       "Secret",
		"type":       "Opaque",
		"metadata": map[string]any{
			"name":      sName,
			"namespace": ns,
			"labels": map[string]any{
				"app.kubernetes.io/managed-by": "vm2api",
				"vm2api.org/cluster-id":        k.clusterID,
				"vm2api.org/kind":              kind,
				"vm2api.org/logical-id":        targetID,
			},
		},
		"data": dataMap,
	}
	existing, err := k.doJSON(ctx, http.MethodGet, fmt.Sprintf("/api/v1/namespaces/%s/secrets/%s", ns, sName), nil)
	if err != nil {
		return nil, err
	}
	if existing.Status == http.StatusNotFound {
		cr, cerr := k.doJSON(ctx, http.MethodPost, fmt.Sprintf("/api/v1/namespaces/%s/secrets", ns), secretBody)
		if cerr != nil || cr.Status < 200 || cr.Status >= 300 {
			if cerr == nil {
				cerr = fmt.Errorf("create secret failed (%d)", cr.Status)
			}
			return nil, cerr
		}
	} else {
		ur, uerr := k.doJSON(ctx, http.MethodPut, fmt.Sprintf("/api/v1/namespaces/%s/secrets/%s", ns, sName), secretBody)
		if uerr != nil || ur.Status < 200 || ur.Status >= 300 {
			if uerr == nil {
				uerr = fmt.Errorf("update secret failed (%d)", ur.Status)
			}
			return nil, uerr
		}
	}
	canon, _ := json.Marshal(dataMap)
	sum := sha256.Sum256(canon)
	return map[string]any{
		"secret_name": sName,
		"keys":        keys,
		"sha256":      hex.EncodeToString(sum[:]),
	}, nil
}

// GetSecretMeta returns ONLY key names, never Secret values.
func (k *KubeClient) GetSecretMeta(ctx context.Context, ns, kind, targetID string) (map[string]any, error) {
	sName := secretNameFor(kind, targetID)
	res, err := k.doJSON(ctx, http.MethodGet, fmt.Sprintf("/api/v1/namespaces/%s/secrets/%s", ns, sName), nil)
	if err != nil {
		return nil, err
	}
	if res.Status == http.StatusNotFound {
		return map[string]any{"exists": false, "secret_name": sName, "keys": []string{}}, nil
	}
	if res.Status < 200 || res.Status >= 300 {
		return nil, fmt.Errorf("get secret failed (%d)", res.Status)
	}
	keys := make([]string, 0)
	if dm, ok := res.Body["data"].(map[string]any); ok {
		for dk := range dm {
			keys = append(keys, dk)
		}
	}
	sort.Strings(keys)
	return map[string]any{"exists": true, "secret_name": sName, "keys": keys}, nil
}

func (k *KubeClient) DeleteSecret(ctx context.Context, ns, kind, targetID string) (map[string]any, error) {
	sName := secretNameFor(kind, targetID)
	res, err := k.doJSON(ctx, http.MethodDelete, fmt.Sprintf("/api/v1/namespaces/%s/secrets/%s", ns, sName), nil)
	if err != nil {
		return nil, err
	}
	if res.Status != http.StatusNotFound && (res.Status < 200 || res.Status >= 300) {
		return nil, fmt.Errorf("delete secret failed (%d)", res.Status)
	}
	return map[string]any{"deleted": true, "secret_name": sName}, nil
}

func (k *KubeClient) inspectNodeFencing(ctx context.Context, nodeName string) (bool, string) {
	if nodeName == "" {
		return false, ""
	}
	nRes, nErr := k.doJSON(ctx, http.MethodGet, "/api/v1/nodes/"+url.PathEscape(nodeName), nil)
	if nErr != nil || nRes.Status < 200 || nRes.Status >= 300 {
		return false, ""
	}
	nMeta, _ := nRes.Body["metadata"].(map[string]any)
	nStatus, _ := nRes.Body["status"].(map[string]any)
	anns := strMap(nMeta["annotations"])
	return anns["vm2api.org/node-fenced"] == "true", nodeReadyStatus(nStatus)
}

func allContainersTerminated(status map[string]any) bool {
	rawList, ok := status["containerStatuses"].([]any)
	if !ok || len(rawList) == 0 {
		return true
	}
	for _, raw := range rawList {
		cs, _ := raw.(map[string]any)
		state, _ := cs["state"].(map[string]any)
		if state == nil {
			return false
		}
		if _, running := state["running"]; running {
			return false
		}
		if _, terminated := state["terminated"]; !terminated {
			return false
		}
	}
	return true
}

// CheckIsolationProof implements D4 affirmative isolation verification.
// Explicitly rejects node heartbeat timeout (Ready=Unknown), deleted Pod records (404),
// and StatefulSet Pod name reuse / UID replacement unless the old node is affirmatively fenced.
func (k *KubeClient) CheckIsolationProof(ctx context.Context, ns, kind, targetID, previousPodUID, previousNodeName string) (map[string]any, error) {
	wName := workloadNameFor(kind, targetID)
	podName := wName + "-0"
	res, err := k.doJSON(ctx, http.MethodGet, fmt.Sprintf("/api/v1/namespaces/%s/pods/%s", ns, podName), nil)
	if err != nil {
		return nil, err
	}
	if res.Status == http.StatusNotFound {
		if previousNodeName != "" {
			fenced, readyStatus := k.inspectNodeFencing(ctx, previousNodeName)
			if fenced {
				return map[string]any{
					"isolated":         true,
					"proof_type":       "node_fenced",
					"reason":           "old node confirmed fenced by infrastructure annotation",
					"previous_pod_uid": nullableStr(previousPodUID),
					"active_pod_uid":   nil,
					"active_node_name": previousNodeName,
				}, nil
			}
			if readyStatus == "Unknown" {
				return map[string]any{
					"isolated":         false,
					"proof_type":       "node_heartbeat_timeout_not_isolation_proof",
					"reason":           "pod record absent while old node heartbeat is Unknown (not isolation proof)",
					"previous_pod_uid": nullableStr(previousPodUID),
					"active_pod_uid":   nil,
					"active_node_name": previousNodeName,
				}, nil
			}
		}
		return map[string]any{
			"isolated":         false,
			"proof_type":       "pod_record_absent_unproven",
			"reason":           "pod record absent without affirmative old-node fencing or graceful drain confirmation",
			"previous_pod_uid": nullableStr(previousPodUID),
			"active_pod_uid":   nil,
			"active_node_name": nullableStr(previousNodeName),
		}, nil
	}
	if res.Status < 200 || res.Status >= 300 {
		return nil, fmt.Errorf("get pod for isolation failed (%d)", res.Status)
	}
	meta, _ := res.Body["metadata"].(map[string]any)
	spec, _ := res.Body["spec"].(map[string]any)
	status, _ := res.Body["status"].(map[string]any)
	uid := strField(meta, "uid")
	phase := strField(status, "phase")
	nodeName := strField(spec, "nodeName")

	if previousPodUID == "" {
		return map[string]any{
			"isolated":         false,
			"proof_type":       "unproven",
			"reason":           "previous_pod_uid is required to verify isolation proof",
			"previous_pod_uid": nil,
			"active_pod_uid":   nullableStr(uid),
			"active_node_name": nullableStr(nodeName),
		}, nil
	}

	if uid == previousPodUID {
		if (phase == "Succeeded" || phase == "Failed") && allContainersTerminated(status) {
			return map[string]any{
				"isolated":         true,
				"proof_type":       "pod_terminated_and_detached",
				"reason":           fmt.Sprintf("previous pod terminated (%s)", phase),
				"previous_pod_uid": previousPodUID,
				"active_pod_uid":   nil,
				"active_node_name": nullableStr(nodeName),
			}, nil
		}
		targetNode := nodeName
		if targetNode == "" {
			targetNode = previousNodeName
		}
		if targetNode != "" {
			fenced, readyStatus := k.inspectNodeFencing(ctx, targetNode)
			if fenced {
				return map[string]any{
					"isolated":         true,
					"proof_type":       "node_fenced",
					"reason":           "old node confirmed fenced by infrastructure annotation",
					"previous_pod_uid": previousPodUID,
					"active_pod_uid":   nil,
					"active_node_name": targetNode,
				}, nil
			}
			if readyStatus == "Unknown" {
				return map[string]any{
					"isolated":         false,
					"proof_type":       "node_heartbeat_timeout_not_isolation_proof",
					"reason":           "node heartbeat timeout is not isolation proof",
					"previous_pod_uid": previousPodUID,
					"active_pod_uid":   uid,
					"active_node_name": targetNode,
				}, nil
			}
		}
		return map[string]any{
			"isolated":         false,
			"proof_type":       "old_pod_still_running",
			"reason":           fmt.Sprintf("previous pod %s is still %s", previousPodUID, phase),
			"previous_pod_uid": previousPodUID,
			"active_pod_uid":   uid,
			"active_node_name": nullableStr(nodeName),
		}, nil
	}

	if previousNodeName != "" && previousNodeName != nodeName {
		fenced, readyStatus := k.inspectNodeFencing(ctx, previousNodeName)
		if fenced {
			return map[string]any{
				"isolated":         true,
				"proof_type":       "node_fenced",
				"reason":           "old node confirmed fenced by infrastructure annotation",
				"previous_pod_uid": previousPodUID,
				"active_pod_uid":   nullableStr(uid),
				"active_node_name": nullableStr(nodeName),
			}, nil
		}
		if readyStatus == "Unknown" {
			return map[string]any{
				"isolated":         false,
				"proof_type":       "node_heartbeat_timeout_not_isolation_proof",
				"reason":           "pod name reused while old node heartbeat is Unknown (not isolation proof)",
				"previous_pod_uid": previousPodUID,
				"active_pod_uid":   nullableStr(uid),
				"active_node_name": nullableStr(nodeName),
			}, nil
		}
	}

	return map[string]any{
		"isolated":         false,
		"proof_type":       "pod_name_reused",
		"reason":           "pod UID changed without affirmative old-node fencing or graceful drain confirmation",
		"previous_pod_uid": previousPodUID,
		"active_pod_uid":   nullableStr(uid),
		"active_node_name": nullableStr(nodeName),
	}, nil
}

// ResolveDispatchEndpoint verifies the target Pod is a vm2api-managed workload
// and returns its exact `host:port` (Pod IP preferred, fallback to Headless DNS).
func (k *KubeClient) ResolveDispatchEndpoint(ctx context.Context, ns, dispatchKind, targetID string) (string, error) {
	wKind := "crag-slot"
	port := k.cragPort
	if dispatchKind == "gemini" {
		wKind = "gemini-shard"
		port = k.geminiPort
	}
	wName := workloadNameFor(wKind, targetID)
	podName := wName + "-0"
	res, err := k.doJSON(ctx, http.MethodGet, fmt.Sprintf("/api/v1/namespaces/%s/pods/%s", ns, podName), nil)
	if err != nil {
		return "", err
	}
	if res.Status == http.StatusNotFound {
		return "", errWorkloadNotFound
	}
	if res.Status < 200 || res.Status >= 300 {
		return "", fmt.Errorf("resolve pod failed (%d)", res.Status)
	}
	meta, _ := res.Body["metadata"].(map[string]any)
	labels := strMap(meta["labels"])
	if labels["app.kubernetes.io/managed-by"] != "vm2api" {
		return "", errWorkloadUnmanaged
	}
	status, _ := res.Body["status"].(map[string]any)
	if podIP := strField(status, "podIP"); podIP != "" {
		return net.JoinHostPort(podIP, strconv.Itoa(port)), nil
	}
	host := fmt.Sprintf("%s.%s.%s.svc.%s", podName, wName, ns, k.serviceDomain)
	return net.JoinHostPort(host, strconv.Itoa(port)), nil
}

var (
	errWorkloadNotFound  = errors.New("managed workload pod not found")
	errWorkloadUnmanaged = errors.New("target pod is not managed by vm2api")
)

func strField(m map[string]any, key string) string {
	if m == nil {
		return ""
	}
	v, _ := m[key].(string)
	return v
}

func intField(m map[string]any, key string) int {
	if m == nil {
		return 0
	}
	switch v := m[key].(type) {
	case float64:
		return int(v)
	case int:
		return v
	default:
		return 0
	}
}

func strMap(raw any) map[string]string {
	out := map[string]string{}
	m, ok := raw.(map[string]any)
	if !ok {
		return out
	}
	for k, v := range m {
		if s, ok := v.(string); ok {
			out[k] = s
		}
	}
	return out
}

func nodeReadyStatus(status map[string]any) string {
	conds, _ := status["conditions"].([]any)
	for _, raw := range conds {
		c, _ := raw.(map[string]any)
		if strField(c, "type") == "Ready" {
			return strField(c, "status")
		}
	}
	return ""
}

func podReady(status map[string]any) bool {
	conds, _ := status["conditions"].([]any)
	for _, raw := range conds {
		c, _ := raw.(map[string]any)
		if strField(c, "type") == "Ready" && strField(c, "status") == "True" {
			return true
		}
	}
	return false
}

func nullableStr(s string) any {
	if s == "" {
		return nil
	}
	return s
}
