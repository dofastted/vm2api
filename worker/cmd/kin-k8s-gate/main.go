package main

import (
	"context"
	"encoding/json"
	"flag"
	"log"
	"os"
	"os/signal"
	"strings"
	"syscall"

	"github.com/dofastted/kin-gateway/worker/internal/k8sgate"
)

func main() {
	configPath := flag.String("config", "", "path to kin-k8s-gate JSON config")
	flag.Parse()
	if strings.TrimSpace(*configPath) == "" {
		log.Fatal("kin-k8s-gate: --config is required")
	}
	data, err := os.ReadFile(*configPath)
	if err != nil {
		log.Fatalf("read k8s gate config: %v", err)
	}
	var cfg k8sgate.Config
	if err = json.Unmarshal(data, &cfg); err != nil {
		log.Fatalf("decode k8s gate config: %v", err)
	}
	if envAdmin := strings.TrimSpace(os.Getenv("KIN_K8S_GATE_ADMIN_TOKEN")); envAdmin != "" {
		cfg.AdminToken = envAdmin
	}
	if envDispatch := strings.TrimSpace(os.Getenv("KIN_K8S_GATE_DISPATCH_TOKEN")); envDispatch != "" {
		cfg.DispatchToken = envDispatch
	}
	srv, err := k8sgate.New(cfg)
	if err != nil {
		log.Fatalf("kin-k8s-gate: %v", err)
	}
	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stop()
	log.Printf("kin-k8s-gate listening on %s (cluster=%s cert_sha256=%s)", cfg.Listen, cfg.ClusterID, srv.CertSHA256())
	if err = srv.Serve(ctx); err != nil {
		log.Fatalf("kin-k8s-gate serve: %v", err)
	}
}
