package egress

import (
	"bytes"
	"context"
	"encoding/binary"
	"errors"
	"io"
	"log"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"golang.org/x/net/dns/dnsmessage"
)

func TestDomainAssociationRewritesOnlyAUniqueName(t *testing.T) {
	now := time.Unix(1_700_000_000, 0)
	var table domainTable
	table.observe(dnsA(t, "api.example.test.", 30, net.IPv4(192, 0, 2, 123)), now)
	got, err := table.rewrite("192.0.2.123:443", now)
	if err != nil || got != "api.example.test:443" {
		t.Fatalf("unique got %q err %v", got, err)
	}
	literal, err := table.rewrite("192.0.2.9:443", now)
	if err != nil || literal != "192.0.2.9:443" {
		t.Fatalf("unmapped got %q err %v", literal, err)
	}
	table.observe(dnsA(t, "cdn.example.test.", 30, net.IPv4(192, 0, 2, 123)), now)
	if _, err = table.rewrite("192.0.2.123:443", now); err == nil {
		t.Fatal("shared address was rewritten")
	}
	if _, err = table.rewrite("192.0.2.123:443", now.Add(time.Hour)); err != nil {
		t.Fatalf("expired association still blocked: %v", err)
	}
}

func TestDomainAssociationFollowsCNAME(t *testing.T) {
	now := time.Unix(1_700_000_000, 0)
	qname := dnsmessage.MustNewName("api.example.test.")
	target := dnsmessage.MustNewName("edge.example.test.")
	msg := dnsmessage.Message{
		Header:    dnsmessage.Header{Response: true, RCode: dnsmessage.RCodeSuccess},
		Questions: []dnsmessage.Question{{Name: qname, Type: dnsmessage.TypeA, Class: dnsmessage.ClassINET}},
		Answers: []dnsmessage.Resource{
			{
				Header: dnsmessage.ResourceHeader{Name: qname, Type: dnsmessage.TypeCNAME, Class: dnsmessage.ClassINET, TTL: 30},
				Body:   &dnsmessage.CNAMEResource{CNAME: target},
			},
			{
				Header: dnsmessage.ResourceHeader{Name: target, Type: dnsmessage.TypeA, Class: dnsmessage.ClassINET, TTL: 30},
				Body:   &dnsmessage.AResource{A: [4]byte{192, 0, 2, 10}},
			},
		},
	}
	packed, err := msg.Pack()
	if err != nil {
		t.Fatal(err)
	}
	var table domainTable
	table.observe(packed, now)
	got, err := table.rewrite("192.0.2.10:443", now)
	if err != nil || got != "api.example.test:443" {
		t.Fatalf("cname got %q err %v", got, err)
	}
}

func TestDomainTableEvictionRetainsSharedAmbiguousIPUntilLongestAssociation(t *testing.T) {
	now := time.Unix(1_700_000_000, 0)
	var table domainTable
	sharedIP := net.IPv4(198, 51, 100, 1)
	table.observe(dnsA(t, "short.cdn.test.", 5, sharedIP), now)
	table.observe(dnsA(t, "long.cdn.test.", 3600, sharedIP), now)

	for i := range domainAssocMaxIP - 1 {
		ip := net.IPv4(10, byte((i>>8)&0xff), byte(i&0xff), 1)
		table.observe(dnsA(t, "host.single.test.", 20, ip), now)
	}
	// Trigger eviction by inserting one more unique IP.
	table.observe(dnsA(t, "newest.single.test.", 30, net.IPv4(203, 0, 113, 9)), now)

	if _, err := table.rewrite("198.51.100.1:443", now); err == nil {
		t.Fatal("shared ambiguous CDN IP was evicted ahead of shorter-lived single-host entries")
	}
}

func TestForwardTCPUsesHostnameOnlyWhenDomainForwardIsOn(t *testing.T) {
	echo := serveEcho(t)
	defer echo.Close()
	got := make(chan socksSeen, 1)
	socks := serveCapturingSOCKS(t, got, echo.Addr().String())
	defer socks.Close()

	now := time.Now()
	on, err := New(Config{ProxyURL: "socks5h://" + socks.Addr().String(), ListenTCP: "127.0.0.1:0", DomainForward: true})
	if err != nil {
		t.Fatal(err)
	}
	on.domains.observe(dnsA(t, "api.example.test.", 60, net.IPv4(192, 0, 2, 123)), now)
	client, peer := net.Pipe()
	defer client.Close()
	errCh := make(chan error, 1)
	go func() { errCh <- on.ForwardTCP(context.Background(), peer, "192.0.2.123:443") }()
	if _, err = client.Write([]byte("ping")); err != nil {
		t.Fatal(err)
	}
	buf := make([]byte, 4)
	_ = client.SetReadDeadline(time.Now().Add(2 * time.Second))
	if _, err = io.ReadFull(client, buf); err != nil {
		t.Fatal(err)
	}
	select {
	case item := <-got:
		if item.atyp != 3 || item.host != "api.example.test" {
			t.Fatalf("connect %#v", item)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("socks connect missing")
	}
	_ = client.Close()

	off, err := New(Config{ProxyURL: "socks5h://127.0.0.1:1", ListenTCP: "127.0.0.1:0"})
	if err != nil {
		t.Fatal(err)
	}
	off.domains.observe(dnsA(t, "api.example.test.", 60, net.IPv4(192, 0, 2, 50)), now)
	dest, err := off.dialDest("192.0.2.50:443")
	if err != nil || dest != "192.0.2.50:443" {
		t.Fatalf("flag off dialed %q err %v", dest, err)
	}

	ambiguousEcho := serveEcho(t)
	defer ambiguousEcho.Close()
	ambiguousGot := make(chan socksSeen, 1)
	ambiguousSocks := serveCapturingSOCKS(t, ambiguousGot, ambiguousEcho.Addr().String())
	defer ambiguousSocks.Close()

	ambiguous, err := New(Config{ProxyURL: "socks5h://" + ambiguousSocks.Addr().String(), ListenTCP: "127.0.0.1:0", DomainForward: true})
	if err != nil {
		t.Fatal(err)
	}
	ambiguous.domains.observe(dnsA(t, "one.example.test.", 60, net.IPv4(192, 0, 2, 77)), now)
	ambiguous.domains.observe(dnsA(t, "two.example.test.", 60, net.IPv4(192, 0, 2, 77)), now)
	left, right := net.Pipe()
	defer left.Close()
	ambErrCh := make(chan error, 1)
	go func() {
		defer right.Close()
		ambErrCh <- ambiguous.ForwardTCP(context.Background(), right, "192.0.2.77:443")
	}()
	if _, err = left.Write([]byte("ping")); err != nil {
		t.Fatal(err)
	}
	ambBuf := make([]byte, 4)
	_ = left.SetReadDeadline(time.Now().Add(2 * time.Second))
	if _, err = io.ReadFull(left, ambBuf); err != nil {
		t.Fatalf("ambiguous non-TLS fallback failed (unexpected RST): %v", err)
	}
	if string(ambBuf) != "ping" {
		t.Fatalf("ambiguous non-TLS echoed %q, want ping", ambBuf)
	}
	select {
	case item := <-ambiguousGot:
		if item.atyp != 1 || item.host != "192.0.2.77" {
			t.Fatalf("ambiguous non-TLS connect %#v, want literal IP 192.0.2.77", item)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("ambiguous socks connect missing")
	}
	_ = left.Close()
	if fErr := <-ambErrCh; fErr != nil {
		t.Fatalf("ambiguous ForwardTCP err = %v", fErr)
	}
}

func TestForwardTCPAmbiguousSharedIPSNIRecoveryAndFallbacks(t *testing.T) {
	now := time.Now()
	sharedIP := net.IPv4(172, 217, 112, 4)

	t.Run("tls_sni_recovers_exact_hostname_and_replays_full_client_hello", func(t *testing.T) {
		hello := buildTestTLSClientHello("play.googleapis.com")
		echo := serveEchoLen(t, len(hello))
		defer echo.Close()
		got := make(chan socksSeen, 1)
		socks := serveCapturingSOCKS(t, got, echo.Addr().String())
		defer socks.Close()

		var logBuf bytes.Buffer
		origOut := log.Writer()
		log.SetOutput(&logBuf)
		defer log.SetOutput(origOut)

		srv, err := New(Config{ProxyURL: "socks5h://" + socks.Addr().String(), ListenTCP: "127.0.0.1:0", DomainForward: true})
		if err != nil {
			t.Fatal(err)
		}
		srv.domains.observe(dnsA(t, "daily-cloudcode-pa.googleapis.com.", 60, sharedIP), now)
		srv.domains.observe(dnsA(t, "play.googleapis.com.", 60, sharedIP), now)

		client, peer := net.Pipe()
		defer client.Close()
		errCh := make(chan error, 1)
		go func() {
			defer peer.Close()
			errCh <- srv.ForwardTCP(context.Background(), peer, "172.217.112.4:443")
		}()

		if _, err = client.Write(hello); err != nil {
			t.Fatal(err)
		}
		replayed := make([]byte, len(hello))
		_ = client.SetReadDeadline(time.Now().Add(2 * time.Second))
		if _, err = io.ReadFull(client, replayed); err != nil {
			t.Fatalf("failed to read echoed ClientHello: %v", err)
		}
		if !bytes.Equal(replayed, hello) {
			t.Fatalf("replayed ClientHello mismatch: got %d bytes, want %d bytes", len(replayed), len(hello))
		}
		select {
		case item := <-got:
			if item.atyp != 3 || item.host != "play.googleapis.com" {
				t.Fatalf("socks connect = %#v, want atyp=3 host=play.googleapis.com", item)
			}
		case <-time.After(2 * time.Second):
			t.Fatal("socks connect missing")
		}
		_ = client.Close()
		if fErr := <-errCh; fErr != nil {
			t.Fatalf("ForwardTCP err = %v", fErr)
		}
		if !strings.Contains(logBuf.String(), "ambiguous_recovered") || !strings.Contains(logBuf.String(), "source=tls_sni") {
			t.Fatalf("expected ambiguous_recovered log, got %q", logBuf.String())
		}
	})

	t.Run("http_host_recovers_exact_hostname_and_replays_request", func(t *testing.T) {
		req := []byte("GET /healthz HTTP/1.1\r\nHost: daily-cloudcode-pa.googleapis.com:80\r\nUser-Agent: test\r\n\r\n")
		echo := serveEchoLen(t, len(req))
		defer echo.Close()
		got := make(chan socksSeen, 1)
		socks := serveCapturingSOCKS(t, got, echo.Addr().String())
		defer socks.Close()

		srv, err := New(Config{ProxyURL: "socks5h://" + socks.Addr().String(), ListenTCP: "127.0.0.1:0", DomainForward: true})
		if err != nil {
			t.Fatal(err)
		}
		srv.domains.observe(dnsA(t, "daily-cloudcode-pa.googleapis.com.", 60, sharedIP), now)
		srv.domains.observe(dnsA(t, "play.googleapis.com.", 60, sharedIP), now)

		client, peer := net.Pipe()
		defer client.Close()
		errCh := make(chan error, 1)
		go func() {
			defer peer.Close()
			errCh <- srv.ForwardTCP(context.Background(), peer, "172.217.112.4:80")
		}()

		if _, err = client.Write(req); err != nil {
			t.Fatal(err)
		}
		replayed := make([]byte, len(req))
		_ = client.SetReadDeadline(time.Now().Add(2 * time.Second))
		if _, err = io.ReadFull(client, replayed); err != nil {
			t.Fatalf("failed to read echoed HTTP request: %v", err)
		}
		if !bytes.Equal(replayed, req) {
			t.Fatalf("replayed HTTP request mismatch")
		}
		select {
		case item := <-got:
			if item.atyp != 3 || item.host != "daily-cloudcode-pa.googleapis.com" {
				t.Fatalf("socks connect = %#v, want atyp=3 host=daily-cloudcode-pa.googleapis.com", item)
			}
		case <-time.After(2 * time.Second):
			t.Fatal("socks connect missing")
		}
		_ = client.Close()
		if fErr := <-errCh; fErr != nil {
			t.Fatalf("ForwardTCP err = %v", fErr)
		}
	})

	t.Run("tls_without_sni_falls_back_to_literal_ip", func(t *testing.T) {
		hello := buildTestTLSClientHello("")
		echo := serveEchoLen(t, len(hello))
		defer echo.Close()
		got := make(chan socksSeen, 1)
		socks := serveCapturingSOCKS(t, got, echo.Addr().String())
		defer socks.Close()

		var logBuf bytes.Buffer
		origOut := log.Writer()
		log.SetOutput(&logBuf)
		defer log.SetOutput(origOut)

		srv, err := New(Config{ProxyURL: "socks5h://" + socks.Addr().String(), ListenTCP: "127.0.0.1:0", DomainForward: true})
		if err != nil {
			t.Fatal(err)
		}
		srv.domains.observe(dnsA(t, "daily-cloudcode-pa.googleapis.com.", 60, sharedIP), now)
		srv.domains.observe(dnsA(t, "play.googleapis.com.", 60, sharedIP), now)

		client, peer := net.Pipe()
		defer client.Close()
		errCh := make(chan error, 1)
		go func() {
			defer peer.Close()
			errCh <- srv.ForwardTCP(context.Background(), peer, "172.217.112.4:443")
		}()

		if _, err = client.Write(hello); err != nil {
			t.Fatal(err)
		}
		replayed := make([]byte, len(hello))
		_ = client.SetReadDeadline(time.Now().Add(2 * time.Second))
		if _, err = io.ReadFull(client, replayed); err != nil {
			t.Fatalf("failed to read echoed no-SNI ClientHello: %v", err)
		}
		if !bytes.Equal(replayed, hello) {
			t.Fatalf("replayed no-SNI ClientHello mismatch")
		}
		select {
		case item := <-got:
			if item.atyp != 1 || item.host != "172.217.112.4" {
				t.Fatalf("socks connect = %#v, want literal IP 172.217.112.4", item)
			}
		case <-time.After(2 * time.Second):
			t.Fatal("socks connect missing")
		}
		_ = client.Close()
		if fErr := <-errCh; fErr != nil {
			t.Fatalf("ForwardTCP err = %v", fErr)
		}
		if !strings.Contains(logBuf.String(), "ambiguous_literal_fallback") || !strings.Contains(logBuf.String(), "reason=no_sni") {
			t.Fatalf("expected ambiguous_literal_fallback no_sni log, got %q", logBuf.String())
		}
	})

	t.Run("spoofed_unobserved_or_loopback_sni_falls_back_to_literal_ip", func(t *testing.T) {
		for _, badSNI := range []string{"localhost", "evil.internal"} {
			hello := buildTestTLSClientHello(badSNI)
			echo := serveEchoLen(t, len(hello))
			defer echo.Close()
			got := make(chan socksSeen, 1)
			socks := serveCapturingSOCKS(t, got, echo.Addr().String())
			defer socks.Close()

			srv, err := New(Config{ProxyURL: "socks5h://" + socks.Addr().String(), ListenTCP: "127.0.0.1:0", DomainForward: true})
			if err != nil {
				t.Fatal(err)
			}
			srv.domains.observe(dnsA(t, "daily-cloudcode-pa.googleapis.com.", 60, sharedIP), now)
			srv.domains.observe(dnsA(t, "play.googleapis.com.", 60, sharedIP), now)

			client, peer := net.Pipe()
			defer client.Close()
			errCh := make(chan error, 1)
			go func() {
				defer peer.Close()
				errCh <- srv.ForwardTCP(context.Background(), peer, "172.217.112.4:443")
			}()

			if _, err = client.Write(hello); err != nil {
				t.Fatal(err)
			}
			replayed := make([]byte, len(hello))
			_ = client.SetReadDeadline(time.Now().Add(2 * time.Second))
			if _, err = io.ReadFull(client, replayed); err != nil {
				t.Fatalf("badSNI=%s read echoed failed: %v", badSNI, err)
			}
			select {
			case item := <-got:
				if item.atyp != 1 || item.host != "172.217.112.4" {
					t.Fatalf("badSNI=%s forwarded %#v instead of literal IP", badSNI, item)
				}
			case <-time.After(2 * time.Second):
				t.Fatalf("badSNI=%s socks connect missing", badSNI)
			}
			_ = client.Close()
			if fErr := <-errCh; fErr != nil {
				t.Fatalf("badSNI=%s ForwardTCP err = %v", badSNI, fErr)
			}
		}
	})

	t.Run("oauth_block_banner_still_rejected_on_ambiguous_ip", func(t *testing.T) {
		srv, err := New(Config{ProxyURL: "socks5h://127.0.0.1:1", ListenTCP: "127.0.0.1:0", DomainForward: true})
		if err != nil {
			t.Fatal(err)
		}
		srv.domains.observe(dnsA(t, "oauth2.googleapis.com.", 60, sharedIP), now)
		srv.domains.observe(dnsA(t, "www.googleapis.com.", 60, sharedIP), now)

		client, peer := net.Pipe()
		defer client.Close()
		go func() { _, _ = client.Write([]byte(OAuthBlockBanner)) }()
		err = srv.ForwardTCP(context.Background(), peer, "172.217.112.4:443")
		var splice *spliceError
		if !errors.As(err, &splice) || splice.class != classOAuthTokenBlocked {
			t.Fatalf("expected classOAuthTokenBlocked, got %v", err)
		}
	})
}

func TestRotatingLogWriterPersistsAndRotatesBoundedFiles(t *testing.T) {
	dir := t.TempDir()
	logPath := filepath.Join(dir, "egress-logs", "egress.log")
	w, err := NewRotatingLogWriter(logPath, 64, 2)
	if err != nil {
		t.Fatal(err)
	}
	defer w.Close()

	for i := range 6 {
		line := []byte("kin-egress line-" + string(rune('0'+i)) + " " + strings.Repeat("x", 30) + "\n")
		if _, err := w.Write(line); err != nil {
			t.Fatalf("write %d: %v", i, err)
		}
	}
	if err := w.Close(); err != nil {
		t.Fatal(err)
	}

	active, err := os.ReadFile(logPath)
	if err != nil {
		t.Fatalf("read active log: %v", err)
	}
	b1, err := os.ReadFile(logPath + ".1")
	if err != nil {
		t.Fatalf("read .1 backup: %v", err)
	}
	b2, err := os.ReadFile(logPath + ".2")
	if err != nil {
		t.Fatalf("read .2 backup: %v", err)
	}
	if _, err := os.Stat(logPath + ".3"); !os.IsNotExist(err) {
		t.Fatalf("unexpected .3 backup beyond maxBackups=2: err=%v", err)
	}
	if len(active) == 0 || len(b1) == 0 || len(b2) == 0 {
		t.Fatalf("expected non-empty active/backups, got lens %d/%d/%d", len(active), len(b1), len(b2))
	}
	if int64(len(active)) > 64 {
		t.Fatalf("active log exceeded cap 64: %d", len(active))
	}
}

func buildTestTLSClientHello(sni string) []byte {
	var body []byte
	body = append(body, 0x03, 0x03)             // TLS 1.2 legacy version
	body = append(body, make([]byte, 32)...)    // random
	body = append(body, 0x00)                   // session_id_len = 0
	body = append(body, 0x00, 0x02, 0x13, 0x01) // cipher_suites (TLS_AES_128_GCM_SHA256)
	body = append(body, 0x01, 0x00)             // compression_methods (null)
	if sni != "" {
		sniBytes := []byte(sni)
		// server_name entry: type(1)=0x00 + len(2) + host
		entry := make([]byte, 3+len(sniBytes))
		entry[0] = 0x00
		binary.BigEndian.PutUint16(entry[1:3], uint16(len(sniBytes)))
		copy(entry[3:], sniBytes)
		// server_name_list: list_len(2) + entry
		extData := make([]byte, 2+len(entry))
		binary.BigEndian.PutUint16(extData[0:2], uint16(len(entry)))
		copy(extData[2:], entry)
		// extension: type(2)=0x0000 + len(2) + extData
		ext := make([]byte, 4+len(extData))
		binary.BigEndian.PutUint16(ext[0:2], 0x0000)
		binary.BigEndian.PutUint16(ext[2:4], uint16(len(extData)))
		copy(ext[4:], extData)
		// extensions length
		var extsLen [2]byte
		binary.BigEndian.PutUint16(extsLen[:], uint16(len(ext)))
		body = append(body, extsLen[:]...)
		body = append(body, ext...)
	}
	// handshake header: ClientHello(0x01) + uint24 length
	hs := make([]byte, 4+len(body))
	hs[0] = 0x01
	hs[1] = byte(len(body) >> 16)
	hs[2] = byte(len(body) >> 8)
	hs[3] = byte(len(body))
	copy(hs[4:], body)
	// TLS record header: Handshake(0x16) + TLS 1.0(0x03, 0x01) + uint16 length
	rec := make([]byte, 5+len(hs))
	rec[0] = 0x16
	rec[1] = 0x03
	rec[2] = 0x01
	binary.BigEndian.PutUint16(rec[3:5], uint16(len(hs)))
	copy(rec[5:], hs)
	return rec
}

func serveEchoLen(t *testing.T, n int) net.Listener {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go func() {
				defer c.Close()
				buf := make([]byte, n)
				_, _ = io.ReadFull(c, buf)
				_, _ = c.Write(buf)
			}()
		}
	}()
	return ln
}

func dnsA(t *testing.T, qname string, ttl uint32, ip net.IP) []byte {
	t.Helper()
	name := dnsmessage.MustNewName(qname)
	v4 := ip.To4()
	if v4 == nil {
		t.Fatalf("need ipv4 %s", ip)
	}
	msg := dnsmessage.Message{
		Header:    dnsmessage.Header{Response: true, RCode: dnsmessage.RCodeSuccess},
		Questions: []dnsmessage.Question{{Name: name, Type: dnsmessage.TypeA, Class: dnsmessage.ClassINET}},
		Answers: []dnsmessage.Resource{{
			Header: dnsmessage.ResourceHeader{Name: name, Type: dnsmessage.TypeA, Class: dnsmessage.ClassINET, TTL: ttl},
			Body:   &dnsmessage.AResource{A: [4]byte{v4[0], v4[1], v4[2], v4[3]}},
		}},
	}
	packed, err := msg.Pack()
	if err != nil {
		t.Fatal(err)
	}
	return packed
}

type socksSeen struct {
	atyp byte
	host string
}

func serveEcho(t *testing.T) net.Listener {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go func() {
				defer c.Close()
				buf := make([]byte, 4)
				_, _ = io.ReadFull(c, buf)
				_, _ = c.Write(buf)
			}()
		}
	}()
	return ln
}

func serveCapturingSOCKS(t *testing.T, got chan<- socksSeen, upstream string) net.Listener {
	t.Helper()
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	go func() {
		c, err := ln.Accept()
		if err != nil {
			return
		}
		defer c.Close()
		head := make([]byte, 2)
		if _, err = io.ReadFull(c, head); err != nil {
			return
		}
		if head[1] > 0 {
			_, _ = io.ReadFull(c, make([]byte, head[1]))
		}
		_, _ = c.Write([]byte{0x05, 0x00})
		req := make([]byte, 4)
		if _, err = io.ReadFull(c, req); err != nil {
			return
		}
		var host string
		switch req[3] {
		case 1:
			addr := make([]byte, 4)
			_, _ = io.ReadFull(c, addr)
			host = net.IP(addr).String()
		case 3:
			n := make([]byte, 1)
			_, _ = io.ReadFull(c, n)
			name := make([]byte, n[0])
			_, _ = io.ReadFull(c, name)
			host = string(name)
		default:
			return
		}
		_, _ = io.ReadFull(c, make([]byte, 2))
		got <- socksSeen{atyp: req[3], host: host}
		up, err := net.Dial("tcp", upstream)
		if err != nil {
			return
		}
		defer up.Close()
		port := make([]byte, 2)
		binary.BigEndian.PutUint16(port, 1)
		_, _ = c.Write([]byte{0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, port[0], port[1]})
		go func() { _, _ = io.Copy(up, c) }()
		_, _ = io.Copy(c, up)
	}()
	return ln
}
