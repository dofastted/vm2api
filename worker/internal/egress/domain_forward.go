package egress

import (
	"bytes"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"log"
	"net"
	"strings"
	"sync"
	"time"

	"golang.org/x/net/dns/dnsmessage"
)

const (
	domainAssocFloor      = 5 * time.Second
	domainAssocCap        = time.Hour
	domainAssocMaxIP      = 4096
	ambiguousPeekMaxBytes = 16*1024 + 5
	ambiguousPeekTimeout  = 200 * time.Millisecond
)

var httpMethodPrefixes = [][]byte{
	[]byte("GET "),
	[]byte("POST "),
	[]byte("PUT "),
	[]byte("HEAD "),
	[]byte("DELETE "),
	[]byte("OPTIONS "),
	[]byte("PATCH "),
	[]byte("CONNECT "),
	[]byte("TRACE "),
}

// domainTable remembers which qname this helper just answered to which IP.
// A later transparent TCP connection is rewritten directly when the mapping is
// unique. Shared CDN/Anycast addresses are disambiguated via peeked TLS SNI or
// HTTP Host against the observed names, falling back cleanly to the literal IP.
type domainTable struct {
	mu   sync.Mutex
	byIP map[string]map[string]time.Time
}

func (t *domainTable) observe(reply []byte, now time.Time) {
	var msg dnsmessage.Message
	if err := msg.Unpack(reply); err != nil || !msg.Response || msg.RCode != dnsmessage.RCodeSuccess {
		return
	}
	cnames := map[string]string{}
	addrs := map[string][]domainAddr{}
	for _, ans := range msg.Answers {
		owner := normalizeDNSName(ans.Header.Name.String())
		if owner == "" {
			continue
		}
		switch body := ans.Body.(type) {
		case *dnsmessage.CNAMEResource:
			if target := normalizeDNSName(body.CNAME.String()); target != "" {
				cnames[owner] = target
			}
		case *dnsmessage.AResource:
			if ip := net.IP(body.A[:]).String(); usableAssocIP(ip) {
				addrs[owner] = append(addrs[owner], domainAddr{ip: ip, ttl: ans.Header.TTL})
			}
		case *dnsmessage.AAAAResource:
			if ip := net.IP(body.AAAA[:]).String(); usableAssocIP(ip) {
				addrs[owner] = append(addrs[owner], domainAddr{ip: ip, ttl: ans.Header.TTL})
			}
		}
	}
	t.mu.Lock()
	defer t.mu.Unlock()
	t.pruneLocked(now)
	for _, question := range msg.Questions {
		if question.Type != dnsmessage.TypeA && question.Type != dnsmessage.TypeAAAA && question.Type != dnsmessage.TypeALL {
			continue
		}
		qname := normalizeDNSName(question.Name.String())
		if qname == "" || net.ParseIP(qname) != nil {
			continue
		}
		seen := map[string]bool{qname: true}
		name := qname
		var found []domainAddr
		for range 8 {
			found = append(found, addrs[name]...)
			next, ok := cnames[name]
			if !ok || seen[next] {
				break
			}
			seen[next] = true
			name = next
		}
		for _, addr := range found {
			t.addLocked(addr.ip, qname, now.Add(assocTTL(addr.ttl)))
		}
	}
}

// rewrite returns the SOCKS dial address. A unique fresh association becomes
// hostname:port. No association keeps the literal. More than one qname fails
// closed instead of picking a CDN name or falling back to the literal.
func (t *domainTable) rewrite(dest string, now time.Time) (string, error) {
	host, port, err := net.SplitHostPort(dest)
	if err != nil {
		return dest, nil
	}
	ip := net.ParseIP(host)
	if ip == nil {
		return dest, nil
	}
	name, kind := t.lookup(ip.String(), now)
	switch kind {
	case "unique":
		return net.JoinHostPort(name, port), nil
	case "ambiguous":
		return "", fmt.Errorf("refusing to guess a hostname for %s", ip.String())
	default:
		return dest, nil
	}
}

func (t *domainTable) lookup(ip string, now time.Time) (string, string) {
	name, kind, _ := t.lookupCandidates(ip, now)
	return name, kind
}

func (t *domainTable) lookupCandidates(ip string, now time.Time) (string, string, map[string]struct{}) {
	t.mu.Lock()
	defer t.mu.Unlock()
	t.pruneLocked(now)
	names := t.byIP[ip]
	switch len(names) {
	case 0:
		return "", "none", nil
	case 1:
		for name := range names {
			return name, "unique", nil
		}
	}
	candidates := make(map[string]struct{}, len(names))
	for name := range names {
		candidates[name] = struct{}{}
	}
	return "", "ambiguous", candidates
}

func (t *domainTable) addLocked(ip, name string, expires time.Time) {
	if t.byIP == nil {
		t.byIP = map[string]map[string]time.Time{}
	}
	if _, ok := t.byIP[ip]; !ok && len(t.byIP) >= domainAssocMaxIP {
		t.evictLocked()
	}
	slot := t.byIP[ip]
	if slot == nil {
		slot = map[string]time.Time{}
		t.byIP[ip] = slot
	}
	if current, ok := slot[name]; !ok || expires.After(current) {
		slot[name] = expires
	}
}

func (t *domainTable) pruneLocked(now time.Time) {
	for ip, names := range t.byIP {
		for name, expires := range names {
			if !expires.After(now) {
				delete(names, name)
			}
		}
		if len(names) == 0 {
			delete(t.byIP, ip)
		}
	}
}

func (t *domainTable) evictLocked() {
	var oldestIP string
	var oldest time.Time
	for ip, names := range t.byIP {
		if len(names) == 0 {
			delete(t.byIP, ip)
			return
		}
		var maxExpires time.Time
		for _, expires := range names {
			if maxExpires.IsZero() || expires.After(maxExpires) {
				maxExpires = expires
			}
		}
		if oldestIP == "" || maxExpires.Before(oldest) || (maxExpires.Equal(oldest) && ip < oldestIP) {
			oldestIP = ip
			oldest = maxExpires
		}
	}
	if oldestIP != "" {
		delete(t.byIP, oldestIP)
	}
}

type domainAddr struct {
	ip  string
	ttl uint32
}

func assocTTL(ttl uint32) time.Duration {
	d := time.Duration(ttl) * time.Second
	if d < domainAssocFloor {
		return domainAssocFloor
	}
	if d > domainAssocCap {
		return domainAssocCap
	}
	return d
}

func normalizeDNSName(name string) string {
	name = strings.TrimSuffix(strings.ToLower(strings.TrimSpace(name)), ".")
	if name == "" || len(name) > 253 {
		return ""
	}
	return name
}

func usableAssocIP(ip string) bool {
	parsed := net.ParseIP(ip)
	if parsed == nil || parsed.IsUnspecified() {
		return false
	}
	return true
}

func (s *Server) dialDest(dest string) (string, error) {
	if s == nil {
		return dest, nil
	}
	return s.dialDestFor(s.rt(), dest)
}

func (s *Server) dialDestFor(rt *runtime, dest string) (string, error) {
	if !rt.cfg.DomainForward {
		return dest, nil
	}
	rewritten, err := s.domains.rewrite(dest, time.Now())
	if err != nil {
		log.Printf("kin-egress domain_forward ambiguous dest=%s: %v", dest, err)
		return "", &spliceError{class: classAmbiguousDomain, dest: dest, err: err}
	}
	if rewritten != dest {
		log.Printf("kin-egress domain_forward hostname literal=%s dial=%s", dest, rewritten)
		return rewritten, nil
	}
	if host, _, splitErr := net.SplitHostPort(dest); splitErr == nil && net.ParseIP(host) != nil {
		log.Printf("kin-egress domain_forward literal dest=%s reason=no_hostname", dest)
	}
	return dest, nil
}

// resolveDialDest picks the upstream dial target for a transparent TCP stream.
// Unique DNS mappings rewrite directly without peeking; shared/ambiguous IPs
// peek the initial TLS ClientHello SNI or plaintext HTTP Host header (without
// consuming bytes from the forwarded stream) and match against observed DNS
// candidates, falling back cleanly to the literal IP instead of RSTing.
func (s *Server) resolveDialDest(rt *runtime, client net.Conn, dest string) (net.Conn, string) {
	if !rt.cfg.DomainForward {
		return client, dest
	}
	host, port, err := net.SplitHostPort(dest)
	if err != nil {
		return client, dest
	}
	ip := net.ParseIP(host)
	if ip == nil {
		return client, dest
	}
	name, kind, candidates := s.domains.lookupCandidates(ip.String(), time.Now())
	switch kind {
	case "unique":
		rewritten := net.JoinHostPort(name, port)
		log.Printf("kin-egress domain_forward hostname literal=%s dial=%s", dest, rewritten)
		return client, rewritten
	case "ambiguous":
		replayed, rawHost, source, reason := peekClientHost(client, ambiguousPeekTimeout)
		if rawHost != "" {
			normHost, valid := validateForwardHost(rawHost)
			if !valid {
				log.Printf("kin-egress domain_forward ambiguous_literal_fallback dest=%s source=%s reason=invalid_host", dest, source)
				return replayed, dest
			}
			if _, matched := candidates[normHost]; matched {
				rewritten := net.JoinHostPort(normHost, port)
				log.Printf("kin-egress domain_forward ambiguous_recovered dest=%s dial=%s source=%s", dest, rewritten, source)
				return replayed, rewritten
			}
			log.Printf("kin-egress domain_forward ambiguous_literal_fallback dest=%s host=%s source=%s reason=host_not_observed", dest, normHost, source)
			return replayed, dest
		}
		if reason == "" {
			reason = "no_sni_or_host"
		}
		log.Printf("kin-egress domain_forward ambiguous_literal_fallback dest=%s reason=%s", dest, reason)
		return replayed, dest
	default:
		log.Printf("kin-egress domain_forward literal dest=%s reason=no_hostname", dest)
		return client, dest
	}
}

func peekClientHost(conn net.Conn, timeout time.Duration) (net.Conn, string, string, string) {
	var peeked []byte
	base := conn
	if pc, ok := conn.(*prefixConn); ok {
		if len(pc.buf) > 0 {
			peeked = append(peeked, pc.buf...)
		}
		base = pc.Conn
	}

	rawHost, source, reason, complete := extractClientHost(peeked)
	if !complete && timeout > 0 {
		_ = base.SetReadDeadline(time.Now().Add(timeout))
		defer base.SetReadDeadline(time.Time{})
		chunk := make([]byte, 4096)
		for len(peeked) < ambiguousPeekMaxBytes {
			limit := min(len(chunk), ambiguousPeekMaxBytes-len(peeked))
			n, err := base.Read(chunk[:limit])
			if n > 0 {
				peeked = append(peeked, chunk[:n]...)
				rawHost, source, reason, complete = extractClientHost(peeked)
				if complete {
					break
				}
			}
			if err != nil {
				if isIdleTimeout(err) {
					reason = "peek_timeout"
				} else if errors.Is(err, io.EOF) {
					reason = "peek_eof"
				} else {
					reason = "peek_error"
				}
				break
			}
		}
	}

	replayed := base
	if len(peeked) > 0 {
		replayed = &prefixConn{Conn: base, buf: peeked}
	}
	return replayed, rawHost, source, reason
}

func extractClientHost(buf []byte) (host, source, reason string, complete bool) {
	if len(buf) == 0 {
		return "", "", "", false
	}
	if buf[0] == 0x16 {
		return parseTLSClientHelloSNI(buf)
	}
	return parseHTTPHost(buf)
}

func parseTLSClientHelloSNI(buf []byte) (host, source, reason string, complete bool) {
	if len(buf) < 5 {
		return "", "", "", false
	}
	if buf[0] != 0x16 || buf[1] != 0x03 || buf[2] > 0x04 {
		return "", "", "not_tls_or_http", true
	}

	var hs []byte
	off := 0
	for off < len(buf) {
		if len(buf)-off < 5 {
			break
		}
		if buf[off] != 0x16 || buf[off+1] != 0x03 || buf[off+2] > 0x04 {
			if len(hs) == 0 {
				return "", "", "not_tls_or_http", true
			}
			break
		}
		recLen := int(binary.BigEndian.Uint16(buf[off+3 : off+5]))
		if recLen == 0 || recLen > 16384 {
			return "", "", "invalid_tls", true
		}
		recEnd := off + 5 + recLen
		if recEnd > len(buf) {
			hs = append(hs, buf[off+5:]...)
			break
		}
		hs = append(hs, buf[off+5:recEnd]...)
		off = recEnd
		if len(hs) >= 4 {
			hsLen := int(hs[1])<<16 | int(hs[2])<<8 | int(hs[3])
			if len(hs) >= 4+hsLen {
				break
			}
		}
	}

	if len(hs) < 4 {
		if len(buf) >= ambiguousPeekMaxBytes {
			return "", "", "tls_truncated", true
		}
		return "", "", "", false
	}
	if hs[0] != 0x01 {
		return "", "", "not_client_hello", true
	}
	hsLen := int(hs[1])<<16 | int(hs[2])<<8 | int(hs[3])
	if len(hs) < 4+hsLen {
		if len(buf) >= ambiguousPeekMaxBytes {
			return "", "", "tls_truncated", true
		}
		return "", "", "", false
	}

	body := hs[4 : 4+hsLen]
	// client_version (2) + random (32)
	pos := 34
	if pos+1 > len(body) {
		return "", "", "invalid_tls", true
	}
	sidLen := int(body[pos])
	pos += 1 + sidLen
	if pos+2 > len(body) {
		return "", "", "invalid_tls", true
	}
	csLen := int(binary.BigEndian.Uint16(body[pos : pos+2]))
	pos += 2 + csLen
	if pos+1 > len(body) {
		return "", "", "invalid_tls", true
	}
	cmLen := int(body[pos])
	pos += 1 + cmLen
	if pos > len(body) {
		return "", "", "invalid_tls", true
	}
	if pos == len(body) {
		return "", "", "no_sni", true
	}
	if pos+2 > len(body) {
		return "", "", "invalid_tls", true
	}
	extLen := int(binary.BigEndian.Uint16(body[pos : pos+2]))
	pos += 2
	extEnd := pos + extLen
	if extEnd > len(body) {
		return "", "", "invalid_tls", true
	}

	for pos+4 <= extEnd {
		extType := binary.BigEndian.Uint16(body[pos : pos+2])
		eLen := int(binary.BigEndian.Uint16(body[pos+2 : pos+4]))
		pos += 4
		if pos+eLen > extEnd {
			return "", "", "invalid_tls", true
		}
		if extType == 0x0000 {
			ext := body[pos : pos+eLen]
			if len(ext) < 2 {
				return "", "", "invalid_tls", true
			}
			listLen := int(binary.BigEndian.Uint16(ext[0:2]))
			if 2+listLen > len(ext) {
				return "", "", "invalid_tls", true
			}
			ep := 2
			listEnd := 2 + listLen
			for ep+3 <= listEnd {
				nameType := ext[ep]
				nameLen := int(binary.BigEndian.Uint16(ext[ep+1 : ep+3]))
				ep += 3
				if ep+nameLen > listEnd {
					return "", "", "invalid_tls", true
				}
				if nameType == 0x00 {
					return string(ext[ep : ep+nameLen]), "tls_sni", "", true
				}
				ep += nameLen
			}
			return "", "", "no_sni", true
		}
		pos += eLen
	}
	return "", "", "no_sni", true
}

func parseHTTPHost(buf []byte) (host, source, reason string, complete bool) {
	matchedMethod := false
	possiblePrefix := false
	for _, m := range httpMethodPrefixes {
		if bytes.HasPrefix(buf, m) {
			matchedMethod = true
			break
		}
		if len(buf) < len(m) && bytes.HasPrefix(m, buf) {
			possiblePrefix = true
		}
	}
	if !matchedMethod {
		if possiblePrefix {
			return "", "", "", false
		}
		return "", "", "not_tls_or_http", true
	}

	nl := bytes.IndexByte(buf, '\n')
	if nl < 0 {
		if len(buf) >= ambiguousPeekMaxBytes {
			return "", "", "http_truncated", true
		}
		return "", "", "", false
	}
	reqLine := bytes.TrimSuffix(buf[:nl], []byte{'\r'})
	if !bytes.Contains(reqLine, []byte(" HTTP/")) {
		return "", "", "not_tls_or_http", true
	}

	rest := buf[nl+1:]
	for {
		idx := bytes.IndexByte(rest, '\n')
		if idx < 0 {
			if len(buf) >= ambiguousPeekMaxBytes {
				return "", "", "http_truncated", true
			}
			return "", "", "", false
		}
		line := bytes.TrimSuffix(rest[:idx], []byte{'\r'})
		rest = rest[idx+1:]
		if len(line) == 0 {
			return "", "", "no_http_host", true
		}
		colon := bytes.IndexByte(line, ':')
		if colon <= 0 {
			continue
		}
		name := strings.TrimSpace(string(line[:colon]))
		if !strings.EqualFold(name, "host") {
			continue
		}
		val := strings.TrimSpace(string(line[colon+1:]))
		if val == "" || strings.HasPrefix(val, "[") {
			return "", "http_host", "invalid_host", true
		}
		if h, _, err := net.SplitHostPort(val); err == nil {
			val = h
		}
		return val, "http_host", "", true
	}
}

func validateForwardHost(raw string) (string, bool) {
	host := normalizeDNSName(raw)
	if host == "" || net.ParseIP(host) != nil {
		return "", false
	}
	if host == "localhost" || strings.HasSuffix(host, ".localhost") {
		return "", false
	}
	for _, label := range strings.Split(host, ".") {
		if len(label) == 0 || len(label) > 63 {
			return "", false
		}
		if label[0] == '-' || label[len(label)-1] == '-' {
			return "", false
		}
		for i := 0; i < len(label); i++ {
			c := label[i]
			if !((c >= 'a' && c <= 'z') || (c >= '0' && c <= '9') || c == '-') {
				return "", false
			}
		}
	}
	return host, true
}
