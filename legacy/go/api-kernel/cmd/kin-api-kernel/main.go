package main

import (
	"context"
	"flag"
	"log"
	"net"
	"net/http"
	"os"
	"os/signal"
	"path/filepath"
	"syscall"
	"time"

	"github.com/dofastted/kin-gateway/api-kernel/internal/pool"
	"github.com/dofastted/kin-gateway/api-kernel/internal/server"
)

func main() {
	socket := flag.String("socket", "", "unix socket path")
	token := flag.String("token", "", "internal token")
	flag.Parse()
	if *socket == "" {
		log.Fatal("-socket is required")
	}
	if err := os.MkdirAll(filepath.Dir(*socket), 0o770); err != nil {
		log.Fatalf("socket dir: %v", err)
	}
	if err := os.Remove(*socket); err != nil && !os.IsNotExist(err) {
		log.Fatalf("remove stale socket: %v", err)
	}
	ln, err := net.Listen("unix", *socket)
	if err != nil {
		log.Fatalf("listen: %v", err)
	}
	if err := os.Chmod(*socket, 0o660); err != nil {
		_ = ln.Close()
		log.Fatalf("chmod socket: %v", err)
	}

	poolMgr := pool.NewManager()
	srv := &http.Server{
		Handler:           (&server.Server{Token: *token, Pool: poolMgr}).Handler(),
		ReadHeaderTimeout: 10 * time.Second,
	}
	go func() {
		if serveErr := srv.Serve(ln); serveErr != nil && serveErr != http.ErrServerClosed {
			log.Fatalf("serve: %v", serveErr)
		}
	}()

	ch := make(chan os.Signal, 1)
	signal.Notify(ch, syscall.SIGINT, syscall.SIGTERM)
	defer signal.Stop(ch)
	<-ch
	ctx, cancel := context.WithTimeout(context.Background(), 5*time.Second)
	defer cancel()
	if err := srv.Shutdown(ctx); err != nil {
		log.Printf("shutdown: %v", err)
	}
	poolMgr.CloseIdleConnections()
	_ = os.Remove(*socket)
}
