package main

import (
	"context"
	"os"
	"path/filepath"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/dofastted/kin-gateway/worker/internal/egress"
)

func TestSighupWithoutConfigFileDoesNotTerminateOrCallReload(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	var reloads atomic.Int32
	stopHup := installSighupReload(ctx, "   ", "socks5h://127.0.0.1:1080", "127.0.0.1:0", "", "p-flag", func(_ egress.Config) error {
		reloads.Add(1)
		return nil
	})
	defer stopHup()

	// Deliver a real SIGHUP to this process: must be absorbed cleanly without killing the process or invoking reload.
	if err := syscall.Kill(os.Getpid(), syscall.SIGHUP); err != nil {
		t.Fatalf("send SIGHUP: %v", err)
	}
	time.Sleep(50 * time.Millisecond)
	if got := reloads.Load(); got != 0 {
		t.Fatalf("flag-only SIGHUP triggered %d reloads, want 0", got)
	}
}

func TestSighupWithConfigFileReloadsAndPreservesFlagOverrides(t *testing.T) {
	dir := t.TempDir()
	cfgPath := filepath.Join(dir, "egress.json")
	if err := os.WriteFile(cfgPath, []byte(`{"proxy_id":"from-file","proxy_url":"socks5h://127.0.0.1:1081","listen_tcp":"127.0.0.1:21001"}`), 0o600); err != nil {
		t.Fatal(err)
	}

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	reloaded := make(chan egress.Config, 1)
	stopHup := installSighupReload(ctx, "  "+cfgPath+"  ", "socks5h://127.0.0.1:9999", "", "", "", func(next egress.Config) error {
		select {
		case reloaded <- next:
		default:
		}
		return nil
	})
	defer stopHup()

	if err := syscall.Kill(os.Getpid(), syscall.SIGHUP); err != nil {
		t.Fatalf("send SIGHUP: %v", err)
	}
	select {
	case got := <-reloaded:
		if got.ProxyID != "from-file" || got.ProxyURL != "socks5h://127.0.0.1:9999" || got.ListenTCP != "127.0.0.1:21001" {
			t.Fatalf("unexpected reloaded config: %+v", got)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for SIGHUP reload")
	}
}
