package main

import (
	"context"
	"encoding/json"
	"flag"
	"fmt"
	"log"
	"os"
	"os/signal"
	"strings"
	"syscall"

	"github.com/dofastted/kin-gateway/worker/internal/egress"
)

func main() {
	configPath := flag.String("config", "", "path to egress JSON config")
	proxyURL := flag.String("socks", "", "socks5h URL (overrides config)")
	listenTCP := flag.String("listen", "", "tcp redirect listen addr")
	listenDNS := flag.String("dns", "", "udp dns listen addr")
	proxyID := flag.String("proxy-id", "", "proxy id for logs")
	flag.Parse()

	cfg, err := loadConfig(*configPath, *proxyURL, *listenTCP, *listenDNS, *proxyID)
	if err != nil {
		log.Fatalf("%v", err)
	}
	logFile := strings.TrimSpace(cfg.LogFile)
	if logFile == "" {
		logFile = strings.TrimSpace(os.Getenv("KIN_EGRESS_LOG_FILE"))
	}
	if logFile != "" {
		logWriter, logErr := egress.NewRotatingLogWriter(logFile, cfg.LogMaxBytes, cfg.LogMaxBackups)
		if logErr != nil {
			log.Printf("kin-egress warning: open log_file %q failed (%v); keeping stderr", logFile, logErr)
		} else {
			defer logWriter.Close()
			log.SetOutput(logWriter)
		}
	}
	srv, err := egress.New(cfg)
	if err != nil {
		log.Fatalf("kin-egress: %v", err)
	}
	ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM)
	defer stop()
	// Always trap SIGHUP (even when configured purely via CLI flags without --config) so an
	// operator or supervisor reload signal never kills kin-egress via the default OS signal handler.
	stopHup := installSighupReload(ctx, *configPath, *proxyURL, *listenTCP, *listenDNS, *proxyID, srv.Reload)
	defer stopHup()
	if err = srv.Serve(ctx); err != nil {
		if logFile != "" {
			log.Printf("kin-egress serve: %v", err)
		} else {
			fmt.Fprintf(os.Stderr, "kin-egress serve: %v\n", err)
		}
		os.Exit(1)
	}
}

func installSighupReload(
	ctx context.Context,
	configPath, proxyURL, listenTCP, listenDNS, proxyID string,
	reload func(egress.Config) error,
) func() {
	hup := make(chan os.Signal, 1)
	signal.Notify(hup, syscall.SIGHUP)
	done := make(chan struct{})
	trimmedPath := strings.TrimSpace(configPath)
	go func() {
		for {
			select {
			case <-done:
				return
			case <-ctx.Done():
				return
			case <-hup:
				if trimmedPath == "" {
					continue
				}
				next, err := loadConfig(trimmedPath, proxyURL, listenTCP, listenDNS, proxyID)
				if err == nil {
					err = reload(next)
				}
				if err != nil {
					log.Printf("kin-egress reload rejected, keeping current config: %v", err)
				}
			}
		}
	}()
	return func() {
		signal.Stop(hup)
		select {
		case <-done:
		default:
			close(done)
		}
	}
}

func loadConfig(configPath, proxyURL, listenTCP, listenDNS, proxyID string) (egress.Config, error) {
	configPath = strings.TrimSpace(configPath)
	cfg := egress.Config{ProxyID: proxyID, ProxyURL: proxyURL, ListenTCP: listenTCP, ListenDNS: listenDNS}
	if configPath == "" {
		return cfg, nil
	}
	data, err := os.ReadFile(configPath)
	if err != nil {
		return cfg, fmt.Errorf("read egress config: %w", err)
	}
	if err = json.Unmarshal(data, &cfg); err != nil {
		return cfg, fmt.Errorf("decode egress config: %w", err)
	}
	if proxyURL != "" {
		cfg.ProxyURL = proxyURL
	}
	if listenTCP != "" {
		cfg.ListenTCP = listenTCP
	}
	if listenDNS != "" {
		cfg.ListenDNS = listenDNS
	}
	if proxyID != "" {
		cfg.ProxyID = proxyID
	}
	return cfg, nil
}
