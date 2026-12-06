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

func compatibilityBody(client compatibilityClient, messages []any, fingerprintText string, extraTools ...map[string]any) map[string]any {
	return map[string]any{
		"system": []any{
			map[string]any{"type": "text", "text": makeBillingLine(client.Version, client.Entrypoint, fingerprintText, "")},
			map[string]any{"type": "text", "text": "You are Claude Code, Anthropic's official CLI for Claude."},
		},
		"metadata": map[string]any{"user_id": makeJSONUserID(testDeviceID64, "", testSessionV4)},
		"tools":    standardCoreTools(extraTools...),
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
				body := compatibilityBody(client, tc.Messages, tc.FingerprintText)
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
				tool := map[string]any{"name": tc.Name, "input_schema": map[string]any{"type": "object"}}
				body := compatibilityBody(client, []any{map[string]any{"role": "user", "content": prompt}}, prompt, tool)
				before, _ := json.Marshal(body)
				headers := validDirectCCHeaders(client.UserAgent, testSessionV4)
				v := VerifyOfficialClaudeCode(headers, body, true)
				if IsOfficialClaudeTool(tool, false) != tc.Valid {
					t.Fatalf("expected IsOfficialClaudeTool(%q)=%v", tc.Name, tc.Valid)
				}
				// Under the 3-core-tool rule (#2975), extra non-clone tools are allowed alongside Bash/Read/Edit.
				if !v.Official || !v.AllowPassthrough || v.HasNonOfficialTools {
					t.Fatalf("expected official with 3 core tools + extra tool %q, got %+v", tc.Name, v)
				}
				after, _ := json.Marshal(body)
				if !bytes.Equal(before, after) {
					t.Fatal("verification must not mutate the request")
				}
				// Without the 3 core tools, a single extra tool must be rejected.
				withoutCoreBody := compatibilityBody(client, []any{map[string]any{"role": "user", "content": prompt}}, prompt)
				withoutCoreBody["tools"] = []any{tool}
				withoutCore := VerifyOfficialClaudeCode(headers, withoutCoreBody, true)
				if withoutCore.Official || withoutCore.AllowPassthrough {
					t.Fatalf("expected missing_standard_tools rejection for %q without core tools, got %+v", tc.Name, withoutCore)
				}
			})
		}
	}
}

func TestSubagentHandbackIdentityGuards(t *testing.T) {
	client := compatibilityClient{Version: "2.1.332", Entrypoint: "claude-vscode", UserAgent: "claude-cli/2.1.332 (external, claude-vscode, agent-sdk/0.3.332)"}
	const prompt = "Return a synthetic subagent report for this unit test."
	handback := map[string]any{"name": "SubagentHandback", "input_schema": map[string]any{"type": "object"}}
	baselineHeaders := validDirectCCHeaders(client.UserAgent, testSessionV4)
	baselineBody := compatibilityBody(client, []any{map[string]any{"role": "user", "content": prompt}}, prompt, handback)
	if base := VerifyOfficialClaudeCode(baselineHeaders, baselineBody, true); !base.Official || !base.AllowPassthrough {
		t.Fatalf("baseline SubagentHandback with 3 core tools must pass: %+v", base)
	}
	for _, guard := range []string{"missing_session", "invalid_user_id", "session_mismatch", "fp3_mismatch", "missing_core_tools"} {
		t.Run(guard, func(t *testing.T) {
			headers := validDirectCCHeaders(client.UserAgent, testSessionV4)
			body := compatibilityBody(client, []any{map[string]any{"role": "user", "content": prompt}}, prompt, handback)
			switch guard {
			case "missing_session":
				delete(headers, "x-claude-code-session-id")
			case "invalid_user_id":
				body["metadata"].(map[string]any)["user_id"] = "invalid"
			case "session_mismatch":
				headers["x-claude-code-session-id"] = testAccountID
			case "fp3_mismatch":
				body["messages"].([]any)[0].(map[string]any)["content"] = "A different synthetic instruction."
			case "missing_core_tools":
				body["tools"] = []any{handback}
			}
			v := VerifyOfficialClaudeCode(headers, body, true)
			if v.Official || v.AllowPassthrough {
				t.Fatalf("identity guard must reject request: %+v", v)
			}
		})
	}
}
