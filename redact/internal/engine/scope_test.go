package redact

import (
	"strings"
	"testing"
)

func key32() []byte {
	k := make([]byte, 32)
	for i := range k {
		k[i] = byte(i + 1)
	}
	return k
}

func TestMaskRestoresInsideScopeOnly(t *testing.T) {
	a, err := NewScope(key32(), "key-a", "sess")
	if err != nil {
		t.Fatal(err)
	}
	b, err := NewScope(key32(), "key-b", "sess")
	if err != nil {
		t.Fatal(err)
	}
	const secret = "sk-proj-Aa1Bb2Cc3Dd4Ee5Ff6Gg"
	masked, n, err := a.MaskText("token "+secret, Options{Secrets: true})
	if err != nil {
		t.Fatal(err)
	}
	if n != 1 || strings.Contains(masked, secret) || !strings.Contains(masked, "{{R_API_KEY_") {
		t.Fatalf("masked=%q n=%d", masked, n)
	}
	if got := a.RestoreText("vendor said "+masked, false); !strings.Contains(got, secret) {
		t.Fatalf("same scope did not restore: %q", got)
	}
	if got := b.RestoreText("vendor said "+masked, false); strings.Contains(got, secret) || got != "vendor said "+masked {
		t.Fatalf("other principal restored or rewrote: %q", got)
	}
	again, _, err := a.MaskText("token "+secret, Options{Secrets: true})
	if err != nil {
		t.Fatal(err)
	}
	if again != masked {
		t.Fatalf("tag unstable:\n%s\n%s", masked, again)
	}
}

func TestJSONKeepsToolID(t *testing.T) {
	s, err := NewScope(key32(), "key-a", "")
	if err != nil {
		t.Fatal(err)
	}
	const phone = "13800138000"
	body := []byte(`{"messages":[{"role":"user","content":"call ` + phone + `"}],"tools":[{"name":"echo","description":"ring ` + phone + `","input_schema":{"type":"object"}}]}`)
	out, n, err := s.MaskBody(body, Options{Secrets: true, Personal: true})
	if err != nil {
		t.Fatal(err)
	}
	if n < 1 || strings.Contains(string(out), phone) {
		t.Fatalf("phone survived: %s n=%d", out, n)
	}
	if !strings.Contains(string(out), `"name":"echo"`) {
		t.Fatalf("tool name changed: %s", out)
	}
	if !strings.Contains(s.RestoreText(string(out), false), phone) {
		t.Fatal("restore lost the phone")
	}
}

func TestGeminiPromptMasksEmailAndOptedInHomePath(t *testing.T) {
	s, err := NewScope(key32(), "key-a", "gemini-session")
	if err != nil {
		t.Fatal(err)
	}
	const email = "pi-check-12345@customer.dev"
	const home = "/Users/alexander/Projects/demo"
	body := []byte(`{"systemInstruction":{"parts":[{"text":"contact ` + email + `; repo ` + home + `"}]}}`)
	masked, n, err := s.MaskBody(body, Options{
		Personal: true,
		Kinds:    map[string]bool{"home": true},
	})
	if err != nil {
		t.Fatal(err)
	}
	if n < 2 || strings.Contains(string(masked), email) || strings.Contains(string(masked), home) {
		t.Fatalf("Gemini prompt retained personal data: n=%d", n)
	}
	if restored := s.RestoreText(string(masked), false); !strings.Contains(restored, email) || !strings.Contains(restored, home) {
		t.Fatal("same-scope restore did not recover the original prompt")
	}
}

func TestSignedSecretRejects(t *testing.T) {
	s, err := NewScope(key32(), "key-a", "s")
	if err != nil {
		t.Fatal(err)
	}
	const secret = "sk-proj-Aa1Bb2Cc3Dd4Ee5Ff6Gg"
	body := []byte(`{"messages":[{"role":"assistant","content":[{"type":"thinking","thinking":"key ` + secret + `","signature":"sig"}]}]}`)
	_, _, err = s.MaskBody(body, Options{Secrets: true})
	if err == nil || err.Error() != "signed_history" {
		t.Fatalf("err=%v", err)
	}
}

func TestMaskDoesNotCorruptExistingExactTag(t *testing.T) {
	s, err := NewScope(key32(), "key-a", "sess")
	if err != nil {
		t.Fatal(err)
	}
	const secret = "sk-proj-Aa1Bb2Cc3Dd4Ee5Ff6Gg"
	opts := Options{Secrets: true, Words: []string{"API_KEY"}}
	masked, n, err := s.MaskText("token "+secret, opts)
	if err != nil || n != 1 || !strings.Contains(masked, "{{R_API_KEY_") {
		t.Fatalf("first pass masked=%q n=%d err=%v", masked, n, err)
	}
	// Re-masking text that already contains an {{R_API_KEY_<26>}} tag must NOT
	// replace "API_KEY" inside the tag even though Words includes "API_KEY".
	remasked, n2, err := s.MaskText(masked+" and API_KEY literal", opts)
	if err != nil {
		t.Fatal(err)
	}
	if n2 != 1 || !strings.HasPrefix(remasked, masked+" and ") {
		t.Fatalf("existing tag was corrupted: remasked=%q n2=%d (orig=%q)", remasked, n2, masked)
	}
	restored := s.RestoreText(remasked, false)
	if restored != "token "+secret+" and API_KEY literal" {
		t.Fatalf("restore failed after re-mask: got %q", restored)
	}
}
