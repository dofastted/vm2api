package strip

import (
	"strings"
	"testing"

	"github.com/dofastted/kin-gateway/protofront/internal/detect"
	"github.com/dofastted/kin-gateway/protofront/internal/ir"
)

func TestNormalizeCragGeminiInboundSystemPlacement(t *testing.T) {
	cases := []struct {
		in   string
		want string
	}{
		{"", "system"},
		{"system", "system"},
		{"  SYSTEM  ", "system"},
		{"unknown", "system"},
		{"user_attachment", "user_attachment"},
		{"  USER_ATTACHMENT ", "user_attachment"},
		{"user-attachment", "user_attachment"},
		{"User-Attachment", "user_attachment"},
		{"attachment", "user_attachment"},
		{"  ATTACHMENT  ", "user_attachment"},
		{"strip", "strip"},
		{"  STRIP ", "strip"},
		{"remove", "strip"},
		{"drop", "strip"},
		{"none", "strip"},
		{"NONE", "strip"},
	}
	for _, tc := range cases {
		if got := NormalizeCragGeminiInboundSystemPlacement(tc.in); got != tc.want {
			t.Errorf("NormalizeCragGeminiInboundSystemPlacement(%q) = %q, want %q", tc.in, got, tc.want)
		}
	}
}

func TestApplyGeminiAntigravityIdempotentGlobalPrompt(t *testing.T) {
	var settings detect.WebSettings
	settings.Compatibility.CragGeminiPromptNormalization = "auto"
	settings.Compatibility.CragGeminiSystemPrompt = "  GLOBAL_POLICY  "

	req := &ir.Request{
		System: []ir.SystemBlock{
			{Text: "Caller instructions"},
		},
		Messages: []ir.Message{
			{Role: "user", Parts: []ir.Part{{Kind: ir.PartText, Text: "hi"}}},
		},
	}

	ApplyGeminiAntigravity(req, settings)
	if len(req.System) != 2 || req.System[0].Text != "GLOBAL_POLICY" || req.System[1].Text != "Caller instructions" {
		t.Fatalf("first apply unexpected req.System: %+v", req.System)
	}

	// Second call must not duplicate GLOBAL_POLICY.
	ApplyGeminiAntigravity(req, settings)
	if len(req.System) != 2 || req.System[0].Text != "GLOBAL_POLICY" || req.System[1].Text != "Caller instructions" {
		t.Fatalf("second apply duplicated global prompt: %+v", req.System)
	}

	// Also idempotent when existing single block already starts with GLOBAL_POLICY.
	req2 := &ir.Request{
		System: []ir.SystemBlock{
			{Text: "GLOBAL_POLICY\n\nCaller instructions"},
		},
		Messages: []ir.Message{
			{Role: "user", Parts: []ir.Part{{Kind: ir.PartText, Text: "hi"}}},
		},
	}
	ApplyGeminiAntigravity(req2, settings)
	if len(req2.System) != 1 || strings.Count(req2.System[0].Text, "GLOBAL_POLICY") != 1 {
		t.Fatalf("prefix-containing system duplicated global prompt: %+v", req2.System)
	}
}

func TestApplyGeminiAntigravityUserAttachmentWithoutGlobalPrompt(t *testing.T) {
	var settings detect.WebSettings
	settings.Compatibility.CragGeminiPromptNormalization = "strict"
	settings.Compatibility.CragGeminiInboundSystemPlacement = "user-attachment"

	req := &ir.Request{
		System: []ir.SystemBlock{
			{Text: "x-anthropic-billing-header: cc_version=2.1;"},
			{Text: "You are Claude Code, Anthropic's official CLI for Claude.\nFollow repo rules."},
		},
		Messages: []ir.Message{
			{
				Role: "user",
				Parts: []ir.Part{
					{Kind: ir.PartImage, MediaType: "image/png", Data: "AAAA"},
					{Kind: ir.PartText, Text: "First turn"},
				},
			},
			{
				Role:  "assistant",
				Parts: []ir.Part{{Kind: ir.PartText, Text: "Ack"}},
			},
			{
				Role:  "user",
				Parts: []ir.Part{{Kind: ir.PartText, Text: "Second turn"}},
			},
		},
	}

	ApplyGeminiAntigravity(req, settings)

	if len(req.System) != 0 {
		t.Fatalf("expected empty req.System when global prompt is unset, got %+v", req.System)
	}
	wantAttachment := "<attached_system_prompt>\nYou are an AI coding assistant.\nFollow repo rules.\n</attached_system_prompt>"

	// First user message preserves image + original text and appends attachment.
	firstUser := req.Messages[0]
	if len(firstUser.Parts) != 3 {
		t.Fatalf("expected 3 parts on first user message, got %+v", firstUser.Parts)
	}
	if firstUser.Parts[0].Kind != ir.PartImage || firstUser.Parts[1].Text != "First turn" {
		t.Fatalf("first user existing parts mutated unexpectedly: %+v", firstUser.Parts)
	}
	if firstUser.Parts[2].Kind != ir.PartText || firstUser.Parts[2].Text != wantAttachment {
		t.Fatalf("unexpected attachment part:\ngot:  %q\nwant: %q", firstUser.Parts[2].Text, wantAttachment)
	}

	// Second user message must remain untouched.
	if len(req.Messages[2].Parts) != 1 || req.Messages[2].Parts[0].Text != "Second turn" {
		t.Fatalf("second user message should be untouched, got %+v", req.Messages[2].Parts)
	}

	// Idempotency: calling again must not duplicate attachment or mutate req.System.
	ApplyGeminiAntigravity(req, settings)
	if len(req.System) != 0 {
		t.Fatalf("second apply expected empty req.System, got %+v", req.System)
	}
	if len(req.Messages[0].Parts) != 3 {
		t.Fatalf("second apply duplicated attachment: %+v", req.Messages[0].Parts)
	}
}

func TestApplyGeminiAntigravityUserAttachmentWithGlobalPromptAndIdempotency(t *testing.T) {
	var settings detect.WebSettings
	settings.Compatibility.CragGeminiPromptNormalization = "auto"
	settings.Compatibility.CragGeminiSystemPrompt = "GLOBAL_POLICY"
	settings.Compatibility.CragGeminiInboundSystemPlacement = "user_attachment"

	req := &ir.Request{
		System: []ir.SystemBlock{
			{Text: "Caller system instructions"},
		},
		Messages: []ir.Message{
			{Role: "user", Parts: []ir.Part{{Kind: ir.PartText, Text: "Hello"}}},
		},
	}

	ApplyGeminiAntigravity(req, settings)

	if len(req.System) != 1 || req.System[0].Text != "GLOBAL_POLICY" {
		t.Fatalf("expected req.System to contain only GLOBAL_POLICY, got %+v", req.System)
	}
	wantAttachment := "<attached_system_prompt>\nCaller system instructions\n</attached_system_prompt>"
	if len(req.Messages[0].Parts) != 2 || req.Messages[0].Parts[1].Text != wantAttachment {
		t.Fatalf("expected attachment on first user message, got %+v", req.Messages[0].Parts)
	}

	// Calling a second time must keep GLOBAL_POLICY in req.System and NOT attach GLOBAL_POLICY to user message.
	ApplyGeminiAntigravity(req, settings)
	if len(req.System) != 1 || req.System[0].Text != "GLOBAL_POLICY" {
		t.Fatalf("second apply altered req.System: %+v", req.System)
	}
	if len(req.Messages[0].Parts) != 2 || req.Messages[0].Parts[1].Text != wantAttachment {
		t.Fatalf("second apply altered user parts: %+v", req.Messages[0].Parts)
	}
}

func TestApplyGeminiAntigravityUserAttachmentSynthesizesUserMessageWhenMissing(t *testing.T) {
	var settings detect.WebSettings
	settings.Compatibility.CragGeminiPromptNormalization = "auto"
	settings.Compatibility.CragGeminiInboundSystemPlacement = "attachment"

	req := &ir.Request{
		System: []ir.SystemBlock{
			{Text: "System-only prompt"},
		},
		Messages: nil,
	}

	ApplyGeminiAntigravity(req, settings)

	if len(req.System) != 0 {
		t.Fatalf("expected cleared req.System, got %+v", req.System)
	}
	wantAttachment := "<attached_system_prompt>\nSystem-only prompt\n</attached_system_prompt>"
	if len(req.Messages) != 1 || req.Messages[0].Role != "user" || len(req.Messages[0].Parts) != 1 || req.Messages[0].Parts[0].Text != wantAttachment {
		t.Fatalf("expected synthesized user message with attachment, got %+v", req.Messages)
	}

	// Idempotent on re-run.
	ApplyGeminiAntigravity(req, settings)
	if len(req.Messages) != 1 || len(req.Messages[0].Parts) != 1 {
		t.Fatalf("second apply duplicated synthesized user message: %+v", req.Messages)
	}
}

func TestApplyGeminiAntigravityStripPlacement(t *testing.T) {
	// Without global system prompt: clears req.System and drops leading & mid-turn system/developer messages.
	var settings detect.WebSettings
	settings.Compatibility.CragGeminiPromptNormalization = "auto"
	settings.Compatibility.CragGeminiInboundSystemPlacement = "strip"

	req := &ir.Request{
		System: []ir.SystemBlock{
			{Text: "Third-party caller system prompt"},
		},
		Messages: []ir.Message{
			{Role: "developer", Parts: []ir.Part{{Kind: ir.PartText, Text: "Leading developer instructions"}}},
			{Role: "user", Parts: []ir.Part{{Kind: ir.PartText, Text: "Hello"}}},
			{Role: "system", Parts: []ir.Part{{Kind: ir.PartText, Text: "Mid-turn system reminder"}}},
			{Role: "assistant", Parts: []ir.Part{{Kind: ir.PartText, Text: "Hi there"}}},
			{Role: "user", Parts: []ir.Part{{Kind: ir.PartText, Text: "Follow up"}}},
		},
	}

	ApplyGeminiAntigravity(req, settings)

	if len(req.System) != 0 {
		t.Fatalf("expected empty req.System in strip mode without global prompt, got %+v", req.System)
	}
	if len(req.Messages) != 3 {
		t.Fatalf("expected 3 non-system messages remaining, got %d: %+v", len(req.Messages), req.Messages)
	}
	if req.Messages[0].Role != "user" || req.Messages[0].Parts[0].Text != "Hello" ||
		req.Messages[1].Role != "assistant" || req.Messages[1].Parts[0].Text != "Hi there" ||
		req.Messages[2].Role != "user" || req.Messages[2].Parts[0].Text != "Follow up" {
		t.Fatalf("unexpected remaining messages: %+v", req.Messages)
	}
	// Ensure nothing was attached to the first user message.
	if len(req.Messages[0].Parts) != 1 {
		t.Fatalf("strip mode must not attach system prompt to user turn: %+v", req.Messages[0].Parts)
	}

	// With global system prompt (and alias "none"): keeps only global prompt in req.System and drops caller system/developer turns.
	settingsWithGlobal := detect.WebSettings{}
	settingsWithGlobal.Compatibility.CragGeminiPromptNormalization = "auto"
	settingsWithGlobal.Compatibility.CragGeminiSystemPrompt = "ADMIN_GLOBAL_POLICY"
	settingsWithGlobal.Compatibility.CragGeminiInboundSystemPlacement = "none"

	req2 := &ir.Request{
		System: []ir.SystemBlock{
			{Text: "Caller system prompt to strip"},
		},
		Messages: []ir.Message{
			{Role: "system", Parts: []ir.Part{{Kind: ir.PartText, Text: "Caller system turn"}}},
			{Role: "user", Parts: []ir.Part{{Kind: ir.PartText, Text: "Question"}}},
			{Role: "developer", Parts: []ir.Part{{Kind: ir.PartText, Text: "Mid-turn developer turn"}}},
		},
	}

	ApplyGeminiAntigravity(req2, settingsWithGlobal)

	if len(req2.System) != 1 || req2.System[0].Text != "ADMIN_GLOBAL_POLICY" {
		t.Fatalf("expected only ADMIN_GLOBAL_POLICY in req.System, got %+v", req2.System)
	}
	if len(req2.Messages) != 1 || req2.Messages[0].Role != "user" || len(req2.Messages[0].Parts) != 1 || req2.Messages[0].Parts[0].Text != "Question" {
		t.Fatalf("expected only user message remaining, got %+v", req2.Messages)
	}

	// Idempotent on re-run.
	ApplyGeminiAntigravity(req2, settingsWithGlobal)
	if len(req2.System) != 1 || req2.System[0].Text != "ADMIN_GLOBAL_POLICY" || len(req2.Messages) != 1 {
		t.Fatalf("second apply in strip mode mutated request: sys=%+v msgs=%+v", req2.System, req2.Messages)
	}
}

func boolPtr(b bool) *bool { return &b }

func TestNormalizeCragGeminiReplacementScopeAndMode(t *testing.T) {
	scopeCases := []struct {
		in   string
		want string
	}{
		{"", "system"},
		{"system", "system"},
		{"prompt", "system"},
		{"提示词", "system"},
		{"系统", "system"},
		{"unknown", "system"},
		{"all", "all"},
		{"GLOBAL", "all"},
		{"全部", "all"},
		{"全局", "all"},
	}
	for _, tc := range scopeCases {
		if got := NormalizeCragGeminiReplacementScope(tc.in); got != tc.want {
			t.Errorf("NormalizeCragGeminiReplacementScope(%q) = %q, want %q", tc.in, got, tc.want)
		}
	}

	modeCases := []struct {
		in   string
		want string
	}{
		{"", "literal"},
		{"literal", "literal"},
		{"wildcard", "wildcard"},
		{"WILDCARD", "wildcard"},
		{"regex", "regex"},
		{"REGEX", "regex"},
		{"other", "literal"},
	}
	for _, tc := range modeCases {
		if got := NormalizeCragGeminiReplacementMode(tc.in); got != tc.want {
			t.Errorf("NormalizeCragGeminiReplacementMode(%q) = %q, want %q", tc.in, got, tc.want)
		}
	}
}

func TestCragGeminiReplacementDisabledAndEmptyDefault(t *testing.T) {
	// Default zero-value WebSettings (disabled, empty rules) must not mutate text.
	var settings detect.WebSettings
	settings.Compatibility.CragGeminiPromptNormalization = "off"
	req := &ir.Request{
		System: []ir.SystemBlock{{Text: "Keep Foo intact"}},
		Messages: []ir.Message{
			{Role: "user", Parts: []ir.Part{{Kind: ir.PartText, Text: "Hello Foo"}}},
		},
	}
	ApplyGeminiAntigravity(req, settings)
	if req.System[0].Text != "Keep Foo intact" || req.Messages[0].Parts[0].Text != "Hello Foo" {
		t.Fatalf("default settings mutated request: sys=%+v msgs=%+v", req.System, req.Messages)
	}

	// Rules present but switch disabled -> must not run.
	settings.Compatibility.CragGeminiReplacementRulesEnabled = false
	settings.Compatibility.CragGeminiReplacementRules = []detect.CragGeminiReplacementRule{
		{ID: "r1", Scope: "all", Mode: "literal", Pattern: "Foo", Replacement: "Bar"},
	}
	ApplyGeminiAntigravity(req, settings)
	if req.System[0].Text != "Keep Foo intact" || req.Messages[0].Parts[0].Text != "Hello Foo" {
		t.Fatalf("disabled replacement rules mutated request: sys=%+v msgs=%+v", req.System, req.Messages)
	}

	// Switch enabled but empty rules -> no-op.
	settings.Compatibility.CragGeminiReplacementRulesEnabled = true
	settings.Compatibility.CragGeminiReplacementRules = nil
	ApplyGeminiAntigravity(req, settings)
	if req.System[0].Text != "Keep Foo intact" || req.Messages[0].Parts[0].Text != "Hello Foo" {
		t.Fatalf("empty replacement rules mutated request: sys=%+v msgs=%+v", req.System, req.Messages)
	}
}

func TestCragGeminiReplacementLiteralWildcardRegex(t *testing.T) {
	// 1. Literal: case-sensitive vs case-insensitive (i), literal $ preserved.
	rLit := CompileCragGeminiReplacementRules(true, []detect.CragGeminiReplacementRule{
		{ID: "lit-cs", Scope: "system", Mode: "literal", Pattern: "Alpha", Flags: "g", Replacement: "$1-Beta"},
		{ID: "lit-ci", Scope: "system", Mode: "literal", Pattern: "gamma", Flags: "gi", Replacement: "Delta"},
		{ID: "lit-off", Enabled: boolPtr(false), Scope: "system", Mode: "literal", Pattern: "Delta", Replacement: "SHOULD_NOT_RUN"},
	})
	got, changed := rLit.ApplySystem("Alpha alpha GAMMA gamma")
	if !changed || got != "$1-Beta alpha Delta Delta" {
		t.Fatalf("literal replacement got %q (changed=%v), want %q", got, changed, "$1-Beta alpha Delta Delta")
	}

	// 2. Wildcard: line-scoped (* -> [^\r\n]*), regex metacharacters escaped.
	rWild := CompileCragGeminiReplacementRules(true, []detect.CragGeminiReplacementRule{
		{ID: "w1", Scope: "system", Mode: "wildcard", Pattern: "prefix.[*]", Flags: "g", Replacement: "REDACTED"},
	})
	gotW, changedW := rWild.ApplySystem("prefix.[secret123]\nline2 prefix.[a\nb]")
	wantW := "REDACTED\nline2 prefix.[a\nb]"
	if !changedW || gotW != wantW {
		t.Fatalf("wildcard replacement got %q (changed=%v), want %q", gotW, changedW, wantW)
	}

	// 3. Regex: $1..$99, $&, $$, and i/m/s flags.
	rRe := CompileCragGeminiReplacementRules(true, []detect.CragGeminiReplacementRule{
		{ID: "re-groups", Scope: "system", Mode: "regex", Pattern: `(\w+)=(\d+)`, Flags: "gi", Replacement: "$1:[$2]($&)$$"},
		{ID: "re-multiline", Scope: "system", Mode: "regex", Pattern: `^secret:.*$`, Flags: "gm", Replacement: "[hidden]"},
		{ID: "re-dotall", Scope: "system", Mode: "regex", Pattern: `<drop>.*?</drop>`, Flags: "gis", Replacement: ""},
	})
	inputRe := "Key=42\nsecret: top\n<DROP>multi\nline</DROP>ok"
	gotRe, changedRe := rRe.ApplySystem(inputRe)
	wantRe := "Key:[42](Key=42)$\n[hidden]\nok"
	if !changedRe || gotRe != wantRe {
		t.Fatalf("regex replacement got %q (changed=%v), want %q", gotRe, changedRe, wantRe)
	}
}

func TestCragGeminiReplacementSafetyLimits(t *testing.T) {
	// Invalid regex, empty pattern, and empty-matching patterns must be skipped safely.
	r := CompileCragGeminiReplacementRules(true, []detect.CragGeminiReplacementRule{
		{ID: "empty", Mode: "literal", Pattern: "", Replacement: "X"},
		{ID: "bad-regex", Mode: "regex", Pattern: "(unclosed", Replacement: "X"},
		{ID: "lookahead", Mode: "regex", Pattern: "(?=foo)foo", Replacement: "X"},
		{ID: "empty-match-regex", Mode: "regex", Pattern: ".*", Replacement: "X"},
		{ID: "empty-match-wild", Mode: "wildcard", Pattern: "*", Replacement: "X"},
		{ID: "valid", Mode: "literal", Pattern: "ok", Replacement: "OK"},
	})
	got, changed := r.ApplySystem("ok")
	if !changed || got != "OK" {
		t.Fatalf("expected only valid rule to run, got %q (changed=%v)", got, changed)
	}

	// Output size cap (256 KB per field): rule that expands past 256 KB is skipped.
	bigReplacement := strings.Repeat("A", 300*1024)
	rCap := CompileCragGeminiReplacementRules(true, []detect.CragGeminiReplacementRule{
		{ID: "blowup", Mode: "literal", Pattern: "x", Replacement: bigReplacement},
	})
	gotCap, changedCap := rCap.ApplySystem("x")
	if changedCap || gotCap != "x" {
		t.Fatalf("expected oversized expansion to be skipped, got len=%d changed=%v", len(gotCap), changedCap)
	}

	// Max 64 rules cap: rule #65 (index 64) must not execute.
	many := make([]detect.CragGeminiReplacementRule, 65)
	for i := 0; i < 64; i++ {
		many[i] = detect.CragGeminiReplacementRule{ID: "noop", Mode: "literal", Pattern: "NEVER_MATCH", Replacement: "Y"}
	}
	many[64] = detect.CragGeminiReplacementRule{ID: "over64", Mode: "literal", Pattern: "keep", Replacement: "REPLACED"}
	rMax := CompileCragGeminiReplacementRules(true, many)
	gotMax, changedMax := rMax.ApplySystem("keep")
	if changedMax || gotMax != "keep" {
		t.Fatalf("expected 65th rule to be ignored by 64-rule cap, got %q (changed=%v)", gotMax, changedMax)
	}
}

func TestApplyGeminiAntigravityReplacementScopesAndPlacements(t *testing.T) {
	// Scope "system" (via alias "提示词") only affects system prompt, NOT messages or tool descriptions.
	var sysOnlySettings detect.WebSettings
	sysOnlySettings.Compatibility.CragGeminiPromptNormalization = "auto"
	sysOnlySettings.Compatibility.CragGeminiSystemPrompt = "GLOBAL TOKEN_A"
	sysOnlySettings.Compatibility.CragGeminiReplacementRulesEnabled = true
	sysOnlySettings.Compatibility.CragGeminiReplacementRules = []detect.CragGeminiReplacementRule{
		{ID: "s1", Scope: "提示词", Mode: "regex", Pattern: `TOKEN_A`, Flags: "g", Replacement: "$&[SYS]"},
	}

	reqSys := &ir.Request{
		System: []ir.SystemBlock{{Text: "Caller TOKEN_A"}},
		Tools:  []ir.Tool{{Kind: "custom", Name: "t1", Description: "Tool TOKEN_A"}},
		Messages: []ir.Message{
			{Role: "user", Parts: []ir.Part{{Kind: ir.PartText, Text: "User TOKEN_A"}}},
			{Role: "assistant", Parts: []ir.Part{{Kind: ir.PartText, Text: "Model TOKEN_A"}}},
			{Role: "user", Parts: []ir.Part{{
				Kind:        ir.PartToolResult,
				ResultText:  "Result TOKEN_A",
				ResultParts: []ir.Part{{Kind: ir.PartText, Text: "Nested TOKEN_A"}},
			}}},
		},
	}
	ApplyGeminiAntigravity(reqSys, sysOnlySettings)
	if len(reqSys.System) != 2 || reqSys.System[0].Text != "GLOBAL TOKEN_A[SYS]" || reqSys.System[1].Text != "Caller TOKEN_A[SYS]" {
		t.Fatalf("scope=system unexpected req.System: %+v", reqSys.System)
	}
	if reqSys.Messages[0].Parts[0].Text != "User TOKEN_A" ||
		reqSys.Messages[1].Parts[0].Text != "Model TOKEN_A" ||
		reqSys.Messages[2].Parts[0].ResultText != "Result TOKEN_A" ||
		reqSys.Messages[2].Parts[0].ResultParts[0].Text != "Nested TOKEN_A" ||
		reqSys.Tools[0].Description != "Tool TOKEN_A" {
		t.Fatalf("scope=system must not mutate messages or tools: msgs=%+v tools=%+v", reqSys.Messages, reqSys.Tools)
	}

	// Scope "all" (via alias "全局") applies to system, user/assistant text, tool_result, and tool descriptions.
	var allSettings detect.WebSettings
	allSettings.Compatibility.CragGeminiPromptNormalization = "auto"
	allSettings.Compatibility.CragGeminiSystemPrompt = "GLOBAL secret_val"
	allSettings.Compatibility.CragGeminiReplacementRulesEnabled = true
	allSettings.Compatibility.CragGeminiReplacementRules = []detect.CragGeminiReplacementRule{
		{ID: "a1", Scope: "全局", Mode: "literal", Pattern: "secret_val", Flags: "gi", Replacement: "PUBLIC"},
	}
	reqAll := &ir.Request{
		System: []ir.SystemBlock{{Text: "Caller SECRET_VAL"}},
		Tools:  []ir.Tool{{Kind: "custom", Name: "t1", Description: "Uses secret_val"}},
		Messages: []ir.Message{
			{Role: "user", Parts: []ir.Part{{Kind: ir.PartText, Text: "Ask secret_val"}}},
			{Role: "assistant", Parts: []ir.Part{{Kind: ir.PartText, Text: "Reply SECRET_VAL"}}},
			{Role: "user", Parts: []ir.Part{{
				Kind:        ir.PartToolResult,
				ResultText:  "Res secret_val",
				ResultParts: []ir.Part{{Kind: ir.PartText, Text: "Part secret_val"}},
			}}},
		},
	}
	ApplyGeminiAntigravity(reqAll, allSettings)
	if len(reqAll.System) != 2 || reqAll.System[0].Text != "GLOBAL PUBLIC" || reqAll.System[1].Text != "Caller PUBLIC" {
		t.Fatalf("scope=all unexpected req.System: %+v", reqAll.System)
	}
	if reqAll.Messages[0].Parts[0].Text != "Ask PUBLIC" ||
		reqAll.Messages[1].Parts[0].Text != "Reply PUBLIC" ||
		reqAll.Messages[2].Parts[0].ResultText != "Res PUBLIC" ||
		reqAll.Messages[2].Parts[0].ResultParts[0].Text != "Part PUBLIC" ||
		reqAll.Tools[0].Description != "Uses PUBLIC" {
		t.Fatalf("scope=all did not replace all content fields: msgs=%+v tools=%+v", reqAll.Messages, reqAll.Tools)
	}

	// Combined with user_attachment placement: caller system is replaced BEFORE wrapping in <attached_system_prompt>.
	var attachSettings detect.WebSettings
	attachSettings.Compatibility.CragGeminiPromptNormalization = "auto"
	attachSettings.Compatibility.CragGeminiSystemPrompt = "GLOBAL OLD_BRAND"
	attachSettings.Compatibility.CragGeminiInboundSystemPlacement = "user_attachment"
	attachSettings.Compatibility.CragGeminiReplacementRulesEnabled = true
	attachSettings.Compatibility.CragGeminiReplacementRules = []detect.CragGeminiReplacementRule{
		{ID: "u1", Scope: "system", Mode: "literal", Pattern: "OLD_BRAND", Flags: "g", Replacement: "NEW_BRAND"},
		{ID: "u2", Scope: "all", Mode: "regex", Pattern: `TAG_(\d+)`, Flags: "g", Replacement: "TAG[$1]"},
	}
	reqAttach := &ir.Request{
		System: []ir.SystemBlock{{Text: "Caller OLD_BRAND TAG_7"}},
		Messages: []ir.Message{
			{Role: "user", Parts: []ir.Part{{Kind: ir.PartText, Text: "User OLD_BRAND TAG_9"}}},
		},
	}
	ApplyGeminiAntigravity(reqAttach, attachSettings)
	if len(reqAttach.System) != 1 || reqAttach.System[0].Text != "GLOBAL NEW_BRAND" {
		t.Fatalf("user_attachment unexpected req.System: %+v", reqAttach.System)
	}
	wantAttach := "<attached_system_prompt>\nCaller NEW_BRAND TAG[7]\n</attached_system_prompt>"
	if len(reqAttach.Messages[0].Parts) != 2 ||
		reqAttach.Messages[0].Parts[0].Text != "User OLD_BRAND TAG[9]" ||
		reqAttach.Messages[0].Parts[1].Text != wantAttach {
		t.Fatalf("user_attachment unexpected user parts: %+v", reqAttach.Messages[0].Parts)
	}

	// Combined with strip placement: global prompt replaced, caller system stripped, scope=all still runs on user messages.
	var stripSettings detect.WebSettings
	stripSettings.Compatibility.CragGeminiPromptNormalization = "auto"
	stripSettings.Compatibility.CragGeminiSystemPrompt = "GLOBAL OLD_BRAND"
	stripSettings.Compatibility.CragGeminiInboundSystemPlacement = "strip"
	stripSettings.Compatibility.CragGeminiReplacementRulesEnabled = true
	stripSettings.Compatibility.CragGeminiReplacementRules = []detect.CragGeminiReplacementRule{
		{ID: "st1", Scope: "system", Mode: "literal", Pattern: "OLD_BRAND", Flags: "g", Replacement: "NEW_BRAND"},
		{ID: "st2", Scope: "all", Mode: "literal", Pattern: "foo", Flags: "g", Replacement: "bar"},
	}
	reqStrip := &ir.Request{
		System: []ir.SystemBlock{{Text: "Drop me"}},
		Messages: []ir.Message{
			{Role: "user", Parts: []ir.Part{{Kind: ir.PartText, Text: "say foo"}}},
		},
	}
	ApplyGeminiAntigravity(reqStrip, stripSettings)
	if len(reqStrip.System) != 1 || reqStrip.System[0].Text != "GLOBAL NEW_BRAND" {
		t.Fatalf("strip placement unexpected req.System: %+v", reqStrip.System)
	}
	if len(reqStrip.Messages) != 1 || reqStrip.Messages[0].Parts[0].Text != "say bar" {
		t.Fatalf("strip placement unexpected req.Messages: %+v", reqStrip.Messages)
	}
}
