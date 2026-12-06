package strip

import (
	"testing"

	"github.com/dofastted/kin-gateway/protofront/internal/detect"
	"github.com/dofastted/kin-gateway/protofront/internal/ir"
)

func TestIsWrappedAndWrapSystemReminder(t *testing.T) {
	t.Run("already_wrapped_idempotent", func(t *testing.T) {
		cases := []string{
			"<system-reminder>\nKeep responses concise.\n</system-reminder>",
			"  \n<SYSTEM-REMINDER>Upper case tags</System-Reminder>\t ",
			"<system-reminder>block 1</system-reminder>\n\n<system-reminder>block 2</system-reminder>",
			"<system-reminder>quotes literal `<system-reminder>` tag</system-reminder>",
		}
		for _, in := range cases {
			if !IsWrappedSystemReminder(in) {
				t.Fatalf("expected IsWrappedSystemReminder(%q)=true", in)
			}
			if got := WrapSystemReminder(in); got != in {
				t.Fatalf("WrapSystemReminder must be idempotent for %q, got %q", in, got)
			}
		}
	})

	t.Run("plain_and_half_wrapped_are_wrapped_once", func(t *testing.T) {
		cases := []struct {
			name string
			in   string
		}{
			{"plain_text", "Always write Go tests."},
			{"leading_closed_plus_trailing_text", "<system-reminder>part 1</system-reminder>\nExtra user rule outside tag"},
			{"unclosed_open_tag", "<system-reminder>\nunclosed reminder text"},
			{"plain_text_between_blocks", "<system-reminder>a</system-reminder> between <system-reminder>b</system-reminder>"},
			{"leading_plain_text", "prefix <system-reminder>a</system-reminder>"},
			{"closing_tag_only", "text</system-reminder>"},
			{"nbsp_outside_tag", "\u00a0<system-reminder>a</system-reminder>"},
		}
		for _, tc := range cases {
			if IsWrappedSystemReminder(tc.in) {
				t.Fatalf("%s: expected IsWrappedSystemReminder(%q)=false", tc.name, tc.in)
			}
			want := "<system-reminder>\n" + tc.in + "\n</system-reminder>"
			if got := WrapSystemReminder(tc.in); got != want {
				t.Fatalf("%s: WrapSystemReminder=%q, want %q", tc.name, got, want)
			}
		}
		if IsWrappedSystemReminder("   \n\t ") {
			t.Fatalf("whitespace-only text must not be considered wrapped")
		}
		if got := WrapSystemReminder("   \n\t "); got != "" {
			t.Fatalf("whitespace-only WrapSystemReminder must return empty string, got %q", got)
		}
	})
}

func TestApplyClaudeCRAG_OfficialCCAllVersionsStripAndRelocate(t *testing.T) {
	var settings detect.WebSettings
	settings.Compatibility.PersonaPreset = "official_full"
	decision := detect.Decision{
		OfficialClient:   true,
		AllowPassthrough: false,
		Reason:           "fixed_official_prompt_mode",
	}

	cc1h := &ir.CacheControl{Type: "ephemeral", TTL: "1h"}
	cc5m := &ir.CacheControl{Type: "ephemeral", TTL: "5m"}

	req := &ir.Request{
		InboundProtocol: ir.ProtoAnthropic,
		Model:           "claude-sonnet-5-5",
		System: []ir.SystemBlock{
			// Billing header -> stripped
			{Text: "x-anthropic-billing-header: cc_version=2.1.241.abc; cc_entrypoint=cli;"},
			// Standalone official identity variants (with/without trailing period) -> stripped
			{Text: "You are Claude Code, Anthropic's official CLI for Claude."},
			{Text: "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK"},
			{Text: "You are a Claude agent, built on Anthropic's Claude Agent SDK."},
			{Text: "You are Claude Code, built on Anthropic's Claude Agent SDK."},
			{Text: "You are Anthropic Claude Agent SDK."},
			{Text: "You are Claude Agent SDK"},
			{Text: "You are Claude Agent SDK running inside claude-desktop."},
			// Dynamic boundary sentinel -> stripped
			{Text: "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__"},
			// Low-version (2.1.241/2.1.296) and high-version (2.1.321/2.1.332) official main prompts & harnesses -> stripped
			{Text: "You are an interactive CLI tool that helps users with software engineering tasks. Use the tools below."},
			{Text: "You are an interactive agent that helps users with software engineering tasks."},
			{Text: "You are an agent working with the user toward their goals."},
			{Text: "Help the user complete the current request."},
			{Text: "# System\nSome system rules.\n# Doing tasks\nDo them carefully."},
			{Text: "# Doing tasks\nFollow steps.\n# Tone and style\nBe concise."},
			{Text: "# Harness\nTools run behind a user-selected permission mode."},
			// Official guidance / model deltas / memory / context / reporting -> stripped
			{Text: "When you use a pronoun for someone, match their preference."},
			{Text: "# Reporting outcomes\nReport exact command results."},
			{Text: "Model delta: Write code that reads like the surrounding code in this repository."},
			{Text: "# Session-specific guidance\n# Memory\nYou have a persistent file-based memory at /home/alice/.claude/projects/repo/memory/"},
			{Text: "You have a persistent file-based memory at /root/.claude/memory\n# Context management\nCompact when long."},
			{Text: "# Context management\nWhen the conversation grows long, summarize cleanly."},
			// Top-level official # Environment block -> stripped
			{Text: "# Environment\nPrimary working directory: /workspace\nPlatform: linux"},
			// --- Retained & relocated blocks (MUST move into messages[0] wrapped in <system-reminder>) ---
			{Text: "You write short session titles for coding conversations.", CacheControl: cc1h},
			{Text: "You are naming a coding session so the user can pick it out of a long list of sessions."},
			{Text: "You are a helpful AI assistant tasked with summarizing conversations."},
			{Text: "You are a file search specialist for Claude Code."},
			{Text: "You are an assistant for performing a web search tool use."},
			{Text: "Custom --append-system-prompt rule referencing # Environment inline.", CacheControl: cc5m},
			{Text: "<application_details>\nClaude is powering Cowork mode inside Desktop.\n</application_details>"},
			{Text: "<system-reminder>\nAlready wrapped MCP instructions.\n</system-reminder>"},
			{Text: "<system-reminder>half</system-reminder>\nTrailing extra instruction"},
		},
		Messages: []ir.Message{
			{
				Role: "user",
				Parts: []ir.Part{
					{Kind: ir.PartText, Text: "Original user turn"},
				},
			},
		},
	}

	if err := ApplyClaudeCRAG(req, decision, settings); err != nil {
		t.Fatalf("ApplyClaudeCRAG failed: %v", err)
	}
	if req.System != nil {
		t.Fatalf("expected req.System=nil in fixed official mode, got %+v", req.System)
	}
	parts := req.Messages[0].Parts
	wantTexts := []string{
		"<system-reminder>\nYou write short session titles for coding conversations.\n</system-reminder>",
		"<system-reminder>\nYou are naming a coding session so the user can pick it out of a long list of sessions.\n</system-reminder>",
		"<system-reminder>\nYou are a helpful AI assistant tasked with summarizing conversations.\n</system-reminder>",
		"<system-reminder>\nYou are a file search specialist for Claude Code.\n</system-reminder>",
		"<system-reminder>\nYou are an assistant for performing a web search tool use.\n</system-reminder>",
		"<system-reminder>\nCustom --append-system-prompt rule referencing # Environment inline.\n</system-reminder>",
		"<system-reminder>\n<application_details>\nClaude is powering Cowork mode inside Desktop.\n</application_details>\n</system-reminder>",
		"<system-reminder>\nAlready wrapped MCP instructions.\n</system-reminder>",
		"<system-reminder>\n<system-reminder>half</system-reminder>\nTrailing extra instruction\n</system-reminder>",
		"Original user turn",
	}
	if len(parts) != len(wantTexts) {
		t.Fatalf("expected %d parts in first user message, got %d: %+v", len(wantTexts), len(parts), parts)
	}
	for i, want := range wantTexts {
		if parts[i].Kind != ir.PartText || parts[i].Text != want {
			t.Fatalf("part[%d]: got %q, want %q", i, parts[i].Text, want)
		}
	}
	if parts[0].CacheControl == nil || parts[0].CacheControl.TTL != "1h" {
		t.Fatalf("expected CacheControl(1h) preserved on relocated part[0], got %+v", parts[0].CacheControl)
	}
	if parts[5].CacheControl == nil || parts[5].CacheControl.TTL != "5m" {
		t.Fatalf("expected CacheControl(5m) preserved on relocated part[5], got %+v", parts[5].CacheControl)
	}
}

func TestApplyClaudeCRAG_ThirdPartySystemRelocateAndWrap(t *testing.T) {
	var settings detect.WebSettings
	settings.Compatibility.PersonaPreset = "official"
	decision := detect.Decision{
		OfficialClient:   false,
		AllowPassthrough: false,
		Reason:           "unofficial_body_forbids_passthrough",
	}

	cc1h := &ir.CacheControl{Type: "ephemeral", TTL: "1h"}
	req := &ir.Request{
		InboundProtocol: ir.ProtoAnthropic,
		Model:           "claude-sonnet-5-5",
		System: []ir.SystemBlock{
			{Text: "x-anthropic-billing-header: cc_version=2.1.321.abc; cc_entrypoint=cli;"},
			{Text: "You are Claude Code, Anthropic's official CLI for Claude."},
			{Text: "__SYSTEM_PROMPT_DYNAMIC_BOUNDARY__"},
			// Third-party prompt containing # Environment or official-sounding prefix MUST NOT be dropped.
			{Text: "# Environment\nThird-party workspace /srv/app", CacheControl: cc1h},
			{Text: "<system-reminder>\nAlready wrapped third-party rule\n</system-reminder>"},
			{Text: "<system-reminder>lead</system-reminder>\nOutside reminder text"},
		},
		Messages: []ir.Message{
			{Role: "user", Parts: []ir.Part{{Kind: ir.PartText, Text: "Hello"}}},
		},
	}

	if err := ApplyClaudeCRAG(req, decision, settings); err != nil {
		t.Fatalf("ApplyClaudeCRAG failed: %v", err)
	}
	if req.System != nil {
		t.Fatalf("expected req.System=nil for third-party in fixed official mode, got %+v", req.System)
	}
	parts := req.Messages[0].Parts
	wantTexts := []string{
		"<system-reminder>\n# Environment\nThird-party workspace /srv/app\n</system-reminder>",
		"<system-reminder>\nAlready wrapped third-party rule\n</system-reminder>",
		"<system-reminder>\n<system-reminder>lead</system-reminder>\nOutside reminder text\n</system-reminder>",
		"Hello",
	}
	if len(parts) != len(wantTexts) {
		t.Fatalf("expected %d parts, got %d: %+v", len(wantTexts), len(parts), parts)
	}
	for i, want := range wantTexts {
		if parts[i].Text != want {
			t.Fatalf("part[%d]: got %q, want %q", i, parts[i].Text, want)
		}
	}
	if parts[0].CacheControl == nil || parts[0].CacheControl.TTL != "1h" {
		t.Fatalf("expected CacheControl(1h) preserved on third-party relocated block, got %+v", parts[0].CacheControl)
	}
}

func TestApplyClaudeCRAG_ZeroAndCustomPreserveSystem(t *testing.T) {
	for _, preset := range []string{"zero", "custom"} {
		var settings detect.WebSettings
		settings.Compatibility.PersonaPreset = preset
		req := &ir.Request{
			InboundProtocol: ir.ProtoAnthropic,
			Model:           "claude-sonnet-5-5",
			System: []ir.SystemBlock{
				{Text: "x-anthropic-billing-header: cc_version=2.1.321.abc; cc_entrypoint=cli;"},
				{Text: "You are Claude Code, Anthropic's official CLI for Claude."},
				{Text: "Caller custom system prompt"},
			},
			Messages: []ir.Message{
				{Role: "user", Parts: []ir.Part{{Kind: ir.PartText, Text: "hi"}}},
			},
		}
		if err := ApplyClaudeCRAG(req, detect.Decision{OfficialClient: true, AllowPassthrough: false}, settings); err != nil {
			t.Fatalf("preset=%s ApplyClaudeCRAG failed: %v", preset, err)
		}
		if len(req.System) != 1 || req.System[0].Text != "Caller custom system prompt" {
			t.Fatalf("preset=%s must preserve caller system block, got %+v", preset, req.System)
		}
		if len(req.Messages[0].Parts) != 1 || req.Messages[0].Parts[0].Text != "hi" {
			t.Fatalf("preset=%s must not relocate caller system into messages[0], got %+v", preset, req.Messages[0].Parts)
		}
	}
}

func TestFoldHistorySystemMessages_IdempotentAndHalfWrapped(t *testing.T) {
	cc := &ir.CacheControl{Type: "ephemeral", TTL: "5m"}
	msgs := []ir.Message{
		{Role: "user", Parts: []ir.Part{{Kind: ir.PartText, Text: "turn 1"}}},
		{Role: "assistant", Parts: []ir.Part{{Kind: ir.PartText, Text: "reply 1"}}},
		{
			Role: "system",
			Parts: []ir.Part{
				{Kind: ir.PartText, Text: "Plain mid-history note", CacheControl: cc},
				{Kind: ir.PartText, Text: "<system-reminder>\nAlready wrapped\n</system-reminder>"},
				{Kind: ir.PartText, Text: "<system-reminder>partial</system-reminder>\nUnwrapped tail"},
			},
		},
		{
			Role: "user",
			Parts: []ir.Part{
				{Kind: ir.PartToolResult, CallID: "tool_1", ResultText: "ok"},
				{Kind: ir.PartText, Text: "turn 2"},
			},
		},
	}

	got := foldHistorySystemMessages(msgs)
	if len(got) != 3 {
		t.Fatalf("expected 3 messages after folding system turn, got %d", len(got))
	}
	u2 := got[2].Parts
	if len(u2) != 5 {
		t.Fatalf("expected 5 parts in turn 2 (tool_result + 3 folded + turn 2), got %d: %+v", len(u2), u2)
	}
	if u2[0].Kind != ir.PartToolResult {
		t.Fatalf("expected tool_result to remain first, got %+v", u2[0])
	}
	if u2[1].Text != "<system-reminder>\nPlain mid-history note\n</system-reminder>" || u2[1].CacheControl != cc {
		t.Fatalf("unexpected folded part[1]: %+v", u2[1])
	}
	if u2[2].Text != "<system-reminder>\nAlready wrapped\n</system-reminder>" {
		t.Fatalf("expected already-wrapped part[2] unchanged, got %q", u2[2].Text)
	}
	if u2[3].Text != "<system-reminder>\n<system-reminder>partial</system-reminder>\nUnwrapped tail\n</system-reminder>" {
		t.Fatalf("expected half-wrapped part[3] to be wrapped, got %q", u2[3].Text)
	}
	if u2[4].Text != "turn 2" {
		t.Fatalf("expected original turn 2 text last, got %q", u2[4].Text)
	}
}
