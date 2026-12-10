package egress

import (
	"errors"
	"io"
	"net"
	"testing"
	"time"
)

func TestOAuthBlockBannerIsNotAPrefixOfTLS(t *testing.T) {
	if OAuthBlockBanner[0] == 0x16 {
		t.Fatal("marker collides with a TLS handshake record")
	}
}

func TestConsumeOAuthBlockDropsMarked443(t *testing.T) {
	client, server := net.Pipe()
	defer client.Close()
	done := make(chan error, 1)
	go func() {
		_, err := client.Write([]byte(OAuthBlockBanner))
		done <- err
	}()
	got, err := consumeOAuthBlock(server, "203.0.113.10:443")
	if err == nil {
		t.Fatal("marked token connect was forwarded")
	}
	var splice *spliceError
	if !errors.As(err, &splice) || splice.class != classOAuthTokenBlocked {
		t.Fatalf("err=%v", err)
	}
	if got != nil {
		t.Fatal("blocked conn was returned")
	}
	select {
	case <-done:
	case <-time.After(time.Second):
		t.Fatal("writer did not finish")
	}
}

func TestConsumeOAuthBlockReplaysOrdinary443(t *testing.T) {
	client, server := net.Pipe()
	defer client.Close()
	payload := []byte{0x16, 0x03, 0x01, 0x00, 0x05}
	go func() { _, _ = client.Write(payload) }()
	got, err := consumeOAuthBlock(server, "203.0.113.10:443")
	if err != nil {
		t.Fatal(err)
	}
	buf := make([]byte, len(payload))
	_ = got.SetReadDeadline(time.Now().Add(time.Second))
	if _, err = io.ReadFull(got, buf); err != nil {
		t.Fatal(err)
	}
	if string(buf) != string(payload) {
		t.Fatalf("replay=%x", buf)
	}
}

func TestConsumeOAuthBlockIgnoresOtherPorts(t *testing.T) {
	client, server := net.Pipe()
	defer client.Close()
	defer server.Close()
	got, err := consumeOAuthBlock(server, "203.0.113.10:80")
	if err != nil {
		t.Fatal(err)
	}
	if got != server {
		t.Fatal("non-443 connect was inspected")
	}
}

func TestConsumeOAuthBlockBlocksSplitBannerNearInitialDeadline(t *testing.T) {
	client, server := net.Pipe()
	defer client.Close()
	defer server.Close()
	done := make(chan error, 1)
	go func() {
		time.Sleep(20 * time.Millisecond)
		if _, err := client.Write([]byte(OAuthBlockBanner[:1])); err != nil {
			done <- err
			return
		}
		// Exceeds initial 30ms first-byte deadline (20ms + 20ms = 40ms),
		// verifying continuation deadline extension catches split packets.
		time.Sleep(20 * time.Millisecond)
		_, err := client.Write([]byte(OAuthBlockBanner[1:]))
		done <- err
	}()

	got, err := consumeOAuthBlock(server, "203.0.113.10:443")
	if err == nil {
		t.Fatal("split OAuth block banner slipped past initial deadline")
	}
	var splice *spliceError
	if !errors.As(err, &splice) || splice.class != classOAuthTokenBlocked {
		t.Fatalf("expected classOAuthTokenBlocked, got %v", err)
	}
	if got != nil {
		t.Fatal("blocked conn was returned")
	}
	select {
	case <-done:
	case <-time.After(time.Second):
		t.Fatal("writer did not finish")
	}
}

func TestConsumeOAuthBlockReturnsEarlyOnKPrefixMismatch(t *testing.T) {
	client, server := net.Pipe()
	defer client.Close()
	defer server.Close()
	payload := []byte("KX")
	go func() {
		_, _ = client.Write(payload[:1])
		_, _ = client.Write(payload[1:])
	}()

	start := time.Now()
	got, err := consumeOAuthBlock(server, "203.0.113.10:443")
	elapsed := time.Since(start)
	if err != nil {
		t.Fatal(err)
	}
	if elapsed >= oauthBlockContinuationWait {
		t.Fatalf("mismatch waited for continuation timeout (%v >= %v)", elapsed, oauthBlockContinuationWait)
	}
	buf := make([]byte, len(payload))
	_ = got.SetReadDeadline(time.Now().Add(time.Second))
	if _, err = io.ReadFull(got, buf); err != nil {
		t.Fatal(err)
	}
	if string(buf) != string(payload) {
		t.Fatalf("replay=%q", buf)
	}
}

type halfCloseSpyConn struct {
	net.Conn
	writeClosed bool
	fullClosed  bool
}

func (h *halfCloseSpyConn) CloseWrite() error {
	h.writeClosed = true
	return nil
}

func (h *halfCloseSpyConn) Close() error {
	h.fullClosed = true
	return nil
}

func TestPrefixConnForwardsCloseWrite(t *testing.T) {
	spy := &halfCloseSpyConn{}
	pc := &prefixConn{Conn: spy, buf: []byte{0x16}}
	if err := pc.CloseWrite(); err != nil {
		t.Fatal(err)
	}
	if !spy.writeClosed || spy.fullClosed {
		t.Fatalf("expected CloseWrite only, got writeClosed=%v fullClosed=%v", spy.writeClosed, spy.fullClosed)
	}
}
