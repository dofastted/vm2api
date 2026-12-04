package detect

import (
	"bytes"
	"encoding/json"
	"os"
	"testing"
)

// Shared synthetic inputs with test/unit/strict-official-cc-verifier.test.mjs.
type compatibilityClient struct {
	Version    string `json:"version"`
	Entrypoint string `json:"entrypoint"`
	UserAgent  string `json:"userAgent"`
	Proxied    bool   `json:"proxied"`
}

func compatibilityBody(client compatibilityClient, messages []any, fingerprintText, toolName string) map[string]any {
	return map[string]any{
		"system": []any{
			map[string]any{"type": "text", "text": makeBillingLine(client.Version, client.Entrypoint, fingerprintText, "")},
			map[string]any{"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
		},
		"metadata": map[string]any{"user_id": makeJSONUserID(testDeviceID64, "", testSessionV4)},
		"tools":    []any{map[string]any{"name": toolName, "input_schema": map[string]any{"type": "object"}}},
		"messages": messages,
	}
}

func TestOfficialCCCompatibility(t *testing.T) {
	data, err := os.ReadFile("../../../test/fixtures/official-cc-compatibility.json")
	if err != nil {
		t.Fatal(err)
	}
	var fixture struct {
		Clients       []compatibilityClient `json:"clients"`
		LocalCommands []struct {
			Name            string `json:"name"`
			Messages        []any  `json:"messages"`
			FingerprintText string `json:"fingerprintText"`
			Valid           bool   `json:"valid"`
		} `json:"localCommands"`
		Tools []struct {
			Name  string `json:"name"`
			Valid bool   `json:"valid"`
		} `json:"tools"`
	}
	if err := json.Unmarshal(data, &fixture); err != nil {
		t.Fatal(err)
	}
	if len(fixture.Clients) == 0 || len(fixture.LocalCommands) == 0 || len(fixture.Tools) == 0 {
		t.Fatal("shared compatibility fixture must not be empty")
	}
	for _, client := range fixture.Clients {
		for _, tc := range fixture.LocalCommands {
			t.Run(client.UserAgent+"/"+tc.Name, func(t *testing.T) {
				body := compatibilityBody(client, tc.Messages, tc.FingerprintText, "Bash")
				before, _ := json.Marshal(body)
				billing := parseBillingHeader(systemTextsFromMap(body), body)
				if billing.Valid != tc.Valid || (!tc.Valid && billing.FailReason != "fp3_mismatch") {
					t.Fatalf("expected billing valid=%v, got %+v", tc.Valid, billing)
				}
				headers := validDirectCCHeaders(client.UserAgent, testSessionV4)
				v := VerifyOfficialClaudeCode(headers, body, true)
				if v.Official != tc.Valid || v.AllowPassthrough != tc.Valid {
					t.Fatalf("expected official=%v, got %+v", tc.Valid, v)
				}
				if tc.Valid && (v.Proxied != client.Proxied || v.Direct == client.Proxied) {
					t.Fatalf("unexpected direct/proxied classification: %+v", v)
				}
				after, _ := json.Marshal(body)
				if !bytes.Equal(before, after) {
					t.Fatal("verification must not mutate the request")
				}
			})
		}
		for _, tc := range fixture.Tools {
			t.Run(client.UserAgent+"/"+tc.Name, func(t *testing.T) {
				const prompt = "Return a synthetic subagent report for this unit test."
				body := compatibilityBody(client, []any{map[string]any{"role": "user", "content": prompt}}, prompt, tc.Name)
				before, _ := json.Marshal(body)
				headers := validDirectCCHeaders(client.UserAgent, testSessionV4)
				v := VerifyOfficialClaudeCode(headers, body, true)
				tool := map[string]any{"name": tc.Name}
				if IsOfficialClaudeTool(tool, false) != tc.Valid || v.Official != tc.Valid || v.AllowPassthrough != tc.Valid || v.HasNonOfficialTools == tc.Valid {
					t.Fatalf("expected official tool=%v, got %+v", tc.Valid, v)
				}
				after, _ := json.Marshal(body)
				if !bytes.Equal(before, after) {
					t.Fatal("verification must not mutate the request")
				}
			})
		}
	}
}

func TestSubagentHandbackIdentityGuards(t *testing.T) {
	client := compatibilityClient{Version: "2.1.332", Entrypoint: "claude-vscode", UserAgent: "claude-cli/2.1.332 (external, claude-vscode, agent-sdk/0.3.332)"}
	const prompt = "Return a synthetic subagent report for this unit test."
	for _, guard := range []string{"missing_session", "invalid_user_id", "session_mismatch", "fp3_mismatch", "extra_tool"} {
		t.Run(guard, func(t *testing.T) {
			headers := validDirectCCHeaders(client.UserAgent, testSessionV4)
			body := compatibilityBody(client, []any{map[string]any{"role": "user", "content": prompt}}, prompt, "SubagentHandback")
			switch guard {
			case "missing_session":
				delete(headers, "x-claude-code-session-id")
			case "invalid_user_id":
				body["metadata"].(map[string]any)["user_id"] = "invalid"
			case "session_mismatch":
				headers["x-claude-code-session-id"] = testAccountID
			case "fp3_mismatch":
				body["messages"].([]any)[0].(map[string]any)["content"] = "A different synthetic instruction."
			case "extra_tool":
				body["tools"] = append(body["tools"].([]any), map[string]any{"name": "bash_exec", "input_schema": map[string]any{"type": "object"}})
			}
			v := VerifyOfficialClaudeCode(headers, body, true)
			if v.Official || v.AllowPassthrough {
				t.Fatalf("identity guard must reject request: %+v", v)
			}
		})
	}
}
