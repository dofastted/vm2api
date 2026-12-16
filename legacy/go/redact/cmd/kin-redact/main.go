package main

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"flag"
	"log"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"syscall"
	"time"

	"github.com/dofastted/kin-gateway/redact/internal/server"
)

func writeCapabilityAtomic(path string, capability string) error {
	dir := filepath.Dir(path)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return err
	}
	tmp, err := os.CreateTemp(dir, ".capability-*")
	if err != nil {
		return err
	}
	tmpName := tmp.Name()
	ok := false
	defer func() {
		if !ok {
			_ = os.Remove(tmpName)
		}
	}()
	if err := tmp.Chmod(0o600); err != nil {
		_ = tmp.Close()
		return err
	}
	if _, err := tmp.WriteString(capability); err != nil {
		_ = tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	if err := os.Rename(tmpName, path); err != nil {
		return err
	}
	ok = true
	return nil
}

func main() {
	sock := flag.String("sock", "", "unix socket path")
	keyPath := flag.String("key", "", "32-byte deployment key file")
	capPath := flag.String("capability", "", "file that receives the process capability")
	flag.Parse()
	if *sock == "" || *keyPath == "" || *capPath == "" {
		log.Fatal("kin-redact: -sock, -key and -capability are required")
	}
	key, err := server.LoadOrCreateKey(*keyPath)
	if err != nil {
		log.Fatal(err)
	}
	buf := make([]byte, 32)
	if _, err := rand.Read(buf); err != nil {
		log.Fatal(err)
	}
	capability := hex.EncodeToString(buf)
	// Bind and listen on the Unix socket BEFORE publishing the capability file,
	// so callers polling for capability never race an unready socket.
	ln, err := server.ListenUnix(*sock)
	if err != nil {
		log.Fatal(err)
	}
	srv := server.New(capability, key)
	httpSrv := &http.Server{
		Handler:           srv.Handler(),
		ReadHeaderTimeout: 10 * time.Second,
	}
	go func() {
		if serveErr := httpSrv.Serve(ln); serveErr != nil && serveErr != http.ErrServerClosed {
			log.Fatalf("kin-redact serve: %v", serveErr)
		}
	}()
	if err := writeCapabilityAtomic(*capPath, capability); err != nil {
		_ = httpSrv.Close()
		_ = os.Remove(*sock)
		log.Fatal(err)
	}

	ch := make(chan os.Signal, 1)
	signal.Notify(ch, syscall.SIGINT, syscall.SIGTERM)
	defer signal.Stop(ch)
	<-ch
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := httpSrv.Shutdown(ctx); err != nil {
		log.Printf("kin-redact shutdown: %v", err)
	}
	_ = os.Remove(*capPath)
	_ = os.Remove(*sock)
}
