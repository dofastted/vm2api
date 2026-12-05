// Package strip implements target-specific inbound fingerprint stripping and
// anti-collision normalization so caller identities, prompts, headers, and
// foreign thinking blobs never collide with native CLIs inside VMs (CRAG CC,
// CRAGGemini agy, and Codex kernel).
package strip

import (
	"fmt"
	"regexp"
	"strings"

	"github.com/dofastted/kin-gateway/protofront/internal/detect"
	"github.com/dofastted/kin-gateway/protofront/internal/ir"
)

const (
	OfficialCCSystemLine                = "You are Claude Code, Anthropic's official CLI for Claude."
	OfficialAgentSDKLine                = "You are a Claude agent, built on Anthropic's Claude Agent SDK."
	CompactIdentityLine                 = "You are Anthropic Claude Agent SDK."
	StableContextBudgetTag              = "<total_tokens>15000000 tokens left</total_tokens>"
	DummyThinkingSignature              = "skip_thought_signature_validator"
	DualUseTriggerOriginal              = "Dual-use security tools (C2 frameworks, credential testing, exploit development) require clear authorization context"
	DualUseTriggerNormalized            = "Dual-use security tools require clear authorization context"
	maxCragGeminiReplacementRules       = 64
	maxCragGeminiReplacementOutputBytes = 256 * 1024
)

var (
	reBillingLine          = regexp.MustCompile(`(?i)^\s*x-anthropic-billing-header:`)
	reVolatileBudget       = regexp.MustCompile(`<total_tokens>\d+ tokens left</total_tokens>`)
	reFenceLine            = regexp.MustCompile("^\\s*(`{3,}|~{3,})")
	reDualUseParenthetical = regexp.MustCompile(`(?i)Dual-use security tools\s*\([^)]*C2 frameworks[^)]*\)\s*require clear authorization context`)
	reThirdPartyIdentity   = regexp.MustCompile(`(?im)^[^\n]*\bYou are (?:Claude Code|OpenCode|Codex|Cursor|Cline|Windsurf|Roo Code|Aider|oh-my-pi)\b[^\n]*$`)
	reHostXMLTag           = regexp.MustCompile(`(?i)<(/?)(antigravity|agy_internal|system_prompt_boundary)\b([^>]*)>`)
)

// --- 1. Claude CRAG Native CLI Anti-Collision Stripping ---

func stripBillingLines(text string) string {
	if !strings.Contains(strings.ToLower(text), "x-anthropic-billing-header:") {
		return text
	}
	lines := strings.Split(text, "\n")
	out := make([]string, 0, len(lines))
	for _, line := range lines {
		if reBillingLine.MatchString(line) {
			continue
		}
		out = append(out, line)
	}
	return strings.TrimSpace(strings.Join(out, "\n"))
}

func isCLIOwnedIdentityText(text string) bool {
	t := strings.TrimSpace(text)
	if t == "" {
		return true
	}
	if reBillingLine.MatchString(t) {
		return true
	}
	if t == OfficialCCSystemLine || t == OfficialAgentSDKLine || t == CompactIdentityLine {
		return true
	}
	if strings.HasPrefix(t, "You are Claude Code") {
		return true
	}
	return false
}

func stabilizeBudget(text string) string {
	if !strings.Contains(text, "<total_tokens>") {
		return text
	}
	return reVolatileBudget.ReplaceAllString(text, StableContextBudgetTag)
}

func hasUsableSignature(sig string) bool {
	s := strings.TrimSpace(sig)
	return len(s) >= 24 && s != DummyThinkingSignature
}

// ApplyClaudeCRAG strips colliding caller fingerprints from req in-place for CRAG native CLI.
// When decision.AllowPassthrough is true, caller system & cache breakpoints are preserved intact
// (validated only, never rewritten), while strictly blocking unsafe/unrepresentable fields.
func ApplyClaudeCRAG(req *ir.Request, decision detect.Decision, settings detect.WebSettings) error {
	// Fail closed on unrepresentable multi-candidate / sampling controls.
	if len(req.Unrepresentable) > 0 {
		first := req.Unrepresentable[0]
		return &ir.ProtocolError{
			Status:  400,
			Code:    "invalid_kernel_request",
			Type:    "invalid_request_error",
			Param:   first,
			Message: fmt.Sprintf("%s: unsupported request field for CRAG kernel", first),
		}
	}

	// Enforce claude_code_only gate before touching system or slots.
	if settings.Compatibility.ClaudeCodeOnly && !decision.OfficialClient {
		return &ir.ProtocolError{
			Status:  403,
			Code:    "claude_code_only",
			Type:    "permission_error",
			Message: "仅允许 Claude Code 家族请求",
		}
	}

	// Metadata is always owned by the VM/CRAG session boundary, never forwarded from caller.
	if req.Metadata != nil {
		req.Metadata = nil
		req.StrippedFields = append(req.StrippedFields, "metadata")
	}

	if decision.AllowPassthrough {
		// Official passthrough: preserve valid caller system, omitted TTLs, and thinking chains,
		// while auto-repairing non-conforming cache breakpoints (max 4, 1h before 5m, none on thinking).
		RepairAnthropicCacheBreakpoints(req)
		return nil
	}

	// Non-passthrough: strip caller billing headers, duplicate CLI identity, and stabilize volatile budget counters.
	cleanedSys := make([]ir.SystemBlock, 0, len(req.System))
	for _, blk := range req.System {
		txt := stripBillingLines(blk.Text)
		txt = stabilizeBudget(txt)
		if strings.TrimSpace(txt) == "" {
			continue
		}
		if isCLIOwnedIdentityText(txt) {
			req.StrippedFields = append(req.StrippedFields, "system.cli_identity")
			continue
		}
		cleanedSys = append(cleanedSys, ir.SystemBlock{Text: txt, CacheControl: blk.CacheControl})
	}
	req.System = cleanedSys

	// Third-party system relocation when claude_code_only is off and caller is unofficial:
	// move foreign system blocks ahead of first user turn so Anthropic OAuth never 400s on third-party system prompts.
	if !decision.OfficialClient && !settings.Compatibility.ClaudeCodeOnly && len(req.System) > 0 {
		movedParts := make([]ir.Part, 0, len(req.System))
		for _, sb := range req.System {
			movedParts = append(movedParts, ir.Part{
				Kind:         ir.PartText,
				Text:         sb.Text,
				CacheControl: sb.CacheControl,
			})
		}
		relocated := false
		for i := range req.Messages {
			if req.Messages[i].Role == "user" {
				req.Messages[i].Parts = append(movedParts, req.Messages[i].Parts...)
				relocated = true
				break
			}
		}
		if !relocated {
			req.Messages = append([]ir.Message{{Role: "user", Parts: movedParts}}, req.Messages...)
		}
		req.System = nil
		req.StrippedFields = append(req.StrippedFields, "system.relocated_third_party")
	}

	// Clean messages: stabilize budget counters, strip unsigned/dummy thinking blocks, strip cache_control on thinking.
	cleanedMsgs := make([]ir.Message, 0, len(req.Messages))
	for _, m := range req.Messages {
		parts := make([]ir.Part, 0, len(m.Parts))
		for _, p := range m.Parts {
			switch p.Kind {
			case ir.PartText:
				p.Text = stabilizeBudget(p.Text)
				parts = append(parts, p)
			case ir.PartThinking:
				p.CacheControl = nil
				if m.Role == "assistant" && hasUsableSignature(p.Signature) {
					parts = append(parts, p)
				} else {
					req.StrippedFields = append(req.StrippedFields, "thinking.unsigned_or_dummy")
				}
			case ir.PartRedactedThinking:
				p.CacheControl = nil
				if m.Role == "assistant" && strings.TrimSpace(p.Data) != "" {
					parts = append(parts, p)
				}
			default:
				parts = append(parts, p)
			}
		}
		if len(parts) > 0 || len(m.OutputConfig) > 0 || len(m.ClearAt) > 0 {
			m.Parts = parts
			cleanedMsgs = append(cleanedMsgs, m)
		}
	}
	req.Messages = cleanedMsgs

	// Fold mid-conversation role=system turns into adjacent user turns as <system-reminder>
	// for CRAG --resume cache prefix stability (mirrors crag-print-prompt.mjs:foldSystemTurns).
	fold := settings.Compatibility.CragFoldHistorySystem == nil || *settings.Compatibility.CragFoldHistorySystem
	if fold {
		req.Messages = foldHistorySystemMessages(req.Messages)
	}
	RepairAnthropicCacheBreakpoints(req)
	return nil
}

func foldHistorySystemMessages(msgs []ir.Message) []ir.Message {
	hasSys := false
	for _, m := range msgs {
		if m.Role == "system" {
			hasSys = true
			break
		}
	}
	if !hasSys {
		return msgs
	}
	out := make([]ir.Message, 0, len(msgs))
	var pending []ir.Part
	for _, m := range msgs {
		if m.Role == "system" && len(m.ClearAt) == 0 {
			for _, p := range m.Parts {
				if p.Kind != ir.PartText || strings.TrimSpace(p.Text) == "" {
					continue
				}
				wrapped := p.Text
				if !strings.HasPrefix(strings.TrimSpace(wrapped), "<system-reminder>") {
					wrapped = "<system-reminder>\n" + wrapped + "\n</system-reminder>"
				}
				rem := ir.Part{Kind: ir.PartText, Text: wrapped, CacheControl: p.CacheControl}
				if len(pending) == 0 && len(out) > 0 && out[len(out)-1].Role == "user" {
					out[len(out)-1].Parts = append(out[len(out)-1].Parts, rem)
				} else {
					pending = append(pending, rem)
				}
			}
			continue
		}
		if len(pending) > 0 && m.Role == "user" {
			// Insert after leading tool_result blocks so Anthropic tool_result ordering stays valid.
			idx := 0
			for idx < len(m.Parts) && m.Parts[idx].Kind == ir.PartToolResult {
				idx++
			}
			merged := make([]ir.Part, 0, len(m.Parts)+len(pending))
			merged = append(merged, m.Parts[:idx]...)
			merged = append(merged, pending...)
			merged = append(merged, m.Parts[idx:]...)
			m.Parts = merged
			pending = nil
		}
		out = append(out, m)
	}
	if len(pending) > 0 {
		out = append(out, ir.Message{Role: "user", Parts: pending})
	}
	return out
}

func normalizeCacheTTLOrDefault(raw string) string {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "5m", "5min", "300":
		return "5m"
	case "1h", "1hr", "60m", "3600", "hour", "1hour", "default":
		return "1h"
	default:
		return "1h"
	}
}

type cacheSlot struct {
	section string
	clear   func()
	getTTL  func() (string, bool)
	setTTL  func(string)
}

// repairCacheSlots enforces the shared Anthropic/CRAG breakpoint budget (<= max,
// sacrificing nested -> stale messages (>2) -> tools -> system -> active messages)
// and monotonic TTL ordering (1h before 5m/omitted).
func repairCacheSlots(slots []cacheSlot, max int) bool {
	changed := false
	if len(slots) > max {
		var nested, tools, system, messages, root []cacheSlot
		for _, s := range slots {
			switch s.section {
			case "nested":
				nested = append(nested, s)
			case "tools":
				tools = append(tools, s)
			case "system":
				system = append(system, s)
			case "messages":
				messages = append(messages, s)
			case "body":
				root = append(root, s)
			}
		}
		msgTail := append(messages, root...)
		keepCutoff := len(msgTail) - 2
		if keepCutoff < 0 {
			keepCutoff = 0
		}
		dropOrder := make([]cacheSlot, 0, len(slots))
		dropOrder = append(dropOrder, nested...)
		dropOrder = append(dropOrder, msgTail[:keepCutoff]...)
		dropOrder = append(dropOrder, tools...)
		dropOrder = append(dropOrder, system...)
		dropOrder = append(dropOrder, msgTail[keepCutoff:]...)
		excess := len(slots) - max
		for i := 0; i < excess && i < len(dropOrder); i++ {
			dropOrder[i].clear()
			changed = true
		}
	}

	sawShort := false
	for _, s := range slots {
		ttl, alive := s.getTTL()
		if !alive {
			continue
		}
		if sawShort && ttl == "1h" {
			s.setTTL("5m")
			ttl = "5m"
			changed = true
		}
		if ttl != "1h" {
			sawShort = true
		}
	}
	return changed
}

// RepairAnthropicCacheBreakpoints auto-repairs non-conforming cache_control markers
// in-place (stripping thinking/malformed markers, trimming >4 breakpoints while
// retaining active message anchors and tail system/tool anchors, and fixing any
// 5m/omitted -> 1h TTL inversion). Returns true when any mutation occurred.
func RepairAnthropicCacheBreakpoints(req *ir.Request) bool {
	if req == nil {
		return false
	}
	changed := false
	cleanCC := func(cc *ir.CacheControl) (*ir.CacheControl, bool) {
		if cc == nil {
			return nil, false
		}
		if cc.Type != "ephemeral" {
			return nil, true
		}
		if cc.TTL != "" && cc.TTL != "5m" && cc.TTL != "1h" {
			cc.TTL = normalizeCacheTTLOrDefault(cc.TTL)
			return cc, true
		}
		return cc, false
	}
	irSlot := func(section string, ref **ir.CacheControl) cacheSlot {
		return cacheSlot{
			section: section,
			clear:   func() { *ref = nil },
			getTTL: func() (string, bool) {
				if *ref == nil {
					return "", false
				}
				return (*ref).TTL, true
			},
			setTTL: func(ttl string) {
				if *ref != nil {
					(*ref).TTL = ttl
				}
			},
		}
	}

	var slots []cacheSlot
	var walkParts func(parts []ir.Part, nested bool)
	walkParts = func(parts []ir.Part, nested bool) {
		for idx := range parts {
			p := &parts[idx]
			if len(p.ResultParts) > 0 {
				walkParts(p.ResultParts, true)
			}
			if p.CacheControl == nil {
				continue
			}
			if p.Kind == ir.PartThinking || p.Kind == ir.PartRedactedThinking {
				p.CacheControl = nil
				changed = true
				continue
			}
			cc, mod := cleanCC(p.CacheControl)
			if mod {
				changed = true
			}
			p.CacheControl = cc
			if p.CacheControl == nil {
				continue
			}
			section := "messages"
			if nested {
				section = "nested"
			}
			slots = append(slots, irSlot(section, &p.CacheControl))
		}
	}

	for i := range req.Tools {
		if req.Tools[i].CacheControl == nil {
			continue
		}
		cc, mod := cleanCC(req.Tools[i].CacheControl)
		if mod {
			changed = true
		}
		req.Tools[i].CacheControl = cc
		if req.Tools[i].CacheControl != nil {
			slots = append(slots, irSlot("tools", &req.Tools[i].CacheControl))
		}
	}
	for i := range req.System {
		if req.System[i].CacheControl == nil {
			continue
		}
		cc, mod := cleanCC(req.System[i].CacheControl)
		if mod {
			changed = true
		}
		req.System[i].CacheControl = cc
		if req.System[i].CacheControl != nil {
			slots = append(slots, irSlot("system", &req.System[i].CacheControl))
		}
	}
	for i := range req.Messages {
		walkParts(req.Messages[i].Parts, false)
	}
	if req.AutomaticCacheControl != nil {
		cc, mod := cleanCC(req.AutomaticCacheControl)
		if mod {
			changed = true
		}
		req.AutomaticCacheControl = cc
		if req.AutomaticCacheControl != nil {
			slots = append(slots, irSlot("body", &req.AutomaticCacheControl))
		}
	}

	return repairCacheSlots(slots, 4) || changed
}

// RepairAnthropicMapCacheBreakpoints applies the same cache_control auto-repair
// directly to a raw Anthropic JSON body map (used when passthrough clones req.Body).
func RepairAnthropicMapCacheBreakpoints(body map[string]any) bool {
	if body == nil {
		return false
	}
	changed := false
	cleanNode := func(node map[string]any, isThinking bool) bool {
		raw, exists := node["cache_control"]
		if !exists {
			return false
		}
		if isThinking || raw == nil {
			delete(node, "cache_control")
			changed = true
			return false
		}
		cc, ok := raw.(map[string]any)
		if !ok {
			delete(node, "cache_control")
			changed = true
			return false
		}
		typ, _ := cc["type"].(string)
		if typ != "ephemeral" {
			delete(node, "cache_control")
			changed = true
			return false
		}
		if rawTTL, hasTTL := cc["ttl"]; hasTTL && rawTTL != nil {
			ttlStr, okStr := rawTTL.(string)
			trimmed := strings.TrimSpace(ttlStr)
			if !okStr || trimmed == "" {
				delete(cc, "ttl")
				changed = true
			} else if trimmed != "5m" && trimmed != "1h" {
				cc["ttl"] = normalizeCacheTTLOrDefault(trimmed)
				changed = true
			} else if ttlStr != trimmed {
				cc["ttl"] = trimmed
				changed = true
			}
		}
		return true
	}
	mapSlot := func(section string, holder map[string]any) cacheSlot {
		return cacheSlot{
			section: section,
			clear:   func() { delete(holder, "cache_control") },
			getTTL: func() (string, bool) {
				cc, ok := holder["cache_control"].(map[string]any)
				if !ok || cc == nil {
					return "", false
				}
				ttl, _ := cc["ttl"].(string)
				return ttl, true
			},
			setTTL: func(ttl string) {
				if cc, ok := holder["cache_control"].(map[string]any); ok && cc != nil {
					cc["ttl"] = ttl
				}
			},
		}
	}

	var slots []cacheSlot
	var walkBlocks func(items []any, section string)
	walkBlocks = func(items []any, section string) {
		for _, item := range items {
			m, ok := item.(map[string]any)
			if !ok {
				continue
			}
			if nested, ok := m["content"].([]any); ok {
				walkBlocks(nested, "nested")
			}
			typ, _ := m["type"].(string)
			isThink := typ == "thinking" || typ == "redacted_thinking"
			if cleanNode(m, isThink) {
				slots = append(slots, mapSlot(section, m))
			}
		}
	}
	if tools, ok := body["tools"].([]any); ok {
		for _, item := range tools {
			if m, ok := item.(map[string]any); ok && cleanNode(m, false) {
				slots = append(slots, mapSlot("tools", m))
			}
		}
	}
	if sys, ok := body["system"].([]any); ok {
		walkBlocks(sys, "system")
	}
	if cragPrompt, ok := body["crag_prompt"].(map[string]any); ok {
		if blocks, ok := cragPrompt["blocks"].([]any); ok {
			walkBlocks(blocks, "system")
		}
	}
	if msgs, ok := body["messages"].([]any); ok {
		for _, item := range msgs {
			m, ok := item.(map[string]any)
			if !ok {
				continue
			}
			if content, ok := m["content"].([]any); ok {
				walkBlocks(content, "messages")
			}
		}
	}
	if cleanNode(body, false) {
		slots = append(slots, mapSlot("body", body))
	}

	return repairCacheSlots(slots, 4) || changed
}

// --- 2. Gemini CRAGGemini (agy) Anti-Collision Normalizer ---

// NormalizeGeminiSystemText mirrors src/lib/gemini/prompt-normalizer.mjs:
// pure & idempotent across fenced code blocks; strips conflicting third-party CLI
// fingerprints and stock dual-use security enumerations that trigger Antigravity 429s.
func NormalizeGeminiSystemText(text, mode string, deconflictHostTags bool) (string, bool) {
	mode = strings.ToLower(strings.TrimSpace(mode))
	if mode == "" {
		mode = "auto"
	}
	if mode == "off" || text == "" {
		return text, false
	}

	lines := strings.Split(text, "\n")
	inFence := false
	fenceChar := byte(0)
	fenceLen := 0
	changed := false
	out := make([]string, 0, len(lines))

	for _, line := range lines {
		if m := reFenceLine.FindStringSubmatch(line); len(m) > 1 {
			marker := m[1]
			if !inFence {
				inFence = true
				fenceChar = marker[0]
				fenceLen = len(marker)
			} else if marker[0] == fenceChar && len(marker) >= fenceLen {
				inFence = false
			}
			out = append(out, line)
			continue
		}
		if inFence {
			out = append(out, line)
			continue
		}
		if reBillingLine.MatchString(line) {
			changed = true
			continue
		}
		next := line
		if reThirdPartyIdentity.MatchString(next) {
			next = reThirdPartyIdentity.ReplaceAllString(next, "You are an AI coding assistant.")
			if next != line {
				changed = true
			}
		}
		if reDualUseParenthetical.MatchString(next) {
			next = reDualUseParenthetical.ReplaceAllString(next, DualUseTriggerNormalized)
			changed = true
		}
		if deconflictHostTags && reHostXMLTag.MatchString(next) {
			next = reHostXMLTag.ReplaceAllString(next, "[$1$2$3]")
			changed = true
		}
		out = append(out, next)
	}
	return strings.TrimSpace(strings.Join(out, "\n")), changed
}

// EscapeLeadingSlash inserts U+200B before a leading '/' command so native agy TUI
// does not intercept caller text as a host slash command.
func EscapeLeadingSlash(text string) (string, bool) {
	if !strings.HasPrefix(text, "/") || strings.HasPrefix(text, "\u200b/") {
		return text, false
	}
	return "\u200b" + text, true
}

// NormalizeCragGeminiInboundSystemPlacement normalizes the inbound system prompt
// placement setting to "user_attachment", "strip", or "system" (default).
func NormalizeCragGeminiInboundSystemPlacement(raw string) string {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "user_attachment", "user-attachment", "attachment":
		return "user_attachment"
	case "strip", "remove", "drop", "none":
		return "strip"
	default:
		return "system"
	}
}

// FormatInboundSystemAttachment wraps normalized caller system text in the
// canonical <attached_system_prompt> envelope for user_attachment placement.
func FormatInboundSystemAttachment(text string) string {
	trimmed := strings.TrimSpace(text)
	if trimmed == "" {
		return ""
	}
	return "<attached_system_prompt>\n" + trimmed + "\n</attached_system_prompt>"
}

func systemBlocksContainPrompt(blocks []ir.SystemBlock, needle string) bool {
	needle = strings.TrimSpace(needle)
	if needle == "" || len(blocks) == 0 {
		return false
	}
	parts := make([]string, 0, len(blocks))
	for _, sb := range blocks {
		t := strings.TrimSpace(sb.Text)
		if t == "" {
			continue
		}
		if t == needle || strings.HasPrefix(t, needle) || strings.Contains(t, needle) {
			return true
		}
		parts = append(parts, t)
	}
	if len(parts) == 0 {
		return false
	}
	joined := strings.Join(parts, "\n\n")
	return strings.HasPrefix(joined, needle) || strings.Contains(joined, needle)
}

func stripLeadingGlobalPrompt(text string, candidates ...string) string {
	t := strings.TrimSpace(text)
	if t == "" {
		return ""
	}
	for _, cand := range candidates {
		c := strings.TrimSpace(cand)
		if c == "" {
			continue
		}
		if t == c {
			return ""
		}
		if strings.HasPrefix(t, c+"\n") {
			return strings.TrimSpace(t[len(c):])
		}
	}
	return t
}

func appendAttachmentToFirstUserMessage(req *ir.Request, attachment string) bool {
	if attachment == "" {
		return false
	}
	firstUserIdx := -1
	for i := range req.Messages {
		if strings.EqualFold(strings.TrimSpace(req.Messages[i].Role), "user") {
			firstUserIdx = i
			break
		}
	}
	if firstUserIdx >= 0 {
		for _, p := range req.Messages[firstUserIdx].Parts {
			if p.Kind == ir.PartText && strings.Contains(p.Text, attachment) {
				return false
			}
		}
		req.Messages[firstUserIdx].Parts = append(req.Messages[firstUserIdx].Parts, ir.Part{
			Kind: ir.PartText,
			Text: attachment,
		})
		return true
	}
	req.Messages = append(req.Messages, ir.Message{
		Role: "user",
		Parts: []ir.Part{{
			Kind: ir.PartText,
			Text: attachment,
		}},
	})
	return true
}

// NormalizeCragGeminiReplacementScope normalizes a replacement rule scope to
// "system" (default) or "all".
func NormalizeCragGeminiReplacementScope(raw string) string {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "all", "global", "全部", "全局":
		return "all"
	case "system", "prompt", "提示词", "系统", "":
		return "system"
	default:
		return "system"
	}
}

// NormalizeCragGeminiReplacementMode normalizes a replacement rule mode to
// "literal" (default), "wildcard", or "regex".
func NormalizeCragGeminiReplacementMode(raw string) string {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "wildcard":
		return "wildcard"
	case "regex":
		return "regex"
	default:
		return "literal"
	}
}

func extractGoInlineFlags(rawFlags string) (prefix string, hasI bool) {
	var hasM, hasS bool
	for _, r := range strings.ToLower(strings.TrimSpace(rawFlags)) {
		switch r {
		case 'i':
			hasI = true
		case 'm':
			hasM = true
		case 's':
			hasS = true
		}
	}
	var b strings.Builder
	if hasI {
		b.WriteByte('i')
	}
	if hasM {
		b.WriteByte('m')
	}
	if hasS {
		b.WriteByte('s')
	}
	if b.Len() == 0 {
		return "", false
	}
	return "(?" + b.String() + ")", hasI
}

func wildcardToRegex(pattern string) string {
	var collapsed strings.Builder
	collapsed.Grow(len(pattern))
	prevStar := false
	for i := 0; i < len(pattern); i++ {
		if pattern[i] == '*' {
			if prevStar {
				continue
			}
			prevStar = true
		} else {
			prevStar = false
		}
		collapsed.WriteByte(pattern[i])
	}
	segments := strings.Split(collapsed.String(), "*")
	for i, seg := range segments {
		segments[i] = regexp.QuoteMeta(seg)
	}
	return strings.Join(segments, `[^\r\n]*`)
}

// translateJSReplacementToGo translates JS String.prototype.replace syntax
// ($1..$99, $&, $$) into Go Regexp.ReplaceAllString syntax (${1}..${99}, ${0}, $$).
func translateJSReplacementToGo(repl string, numSubexp int) string {
	if !strings.ContainsRune(repl, '$') {
		return repl
	}
	var b strings.Builder
	b.Grow(len(repl) + 8)
	for i := 0; i < len(repl); {
		if repl[i] != '$' {
			b.WriteByte(repl[i])
			i++
			continue
		}
		if i+1 >= len(repl) {
			b.WriteString("$$")
			i++
			continue
		}
		next := repl[i+1]
		switch {
		case next == '$':
			b.WriteString("$$")
			i += 2
		case next == '&':
			b.WriteString("${0}")
			i += 2
		case next >= '1' && next <= '9':
			if i+2 < len(repl) && repl[i+2] >= '0' && repl[i+2] <= '9' {
				two := int(next-'0')*10 + int(repl[i+2]-'0')
				if two <= numSubexp {
					fmt.Fprintf(&b, "${%d}", two)
					i += 3
					continue
				}
			}
			one := int(next - '0')
			if one <= numSubexp {
				fmt.Fprintf(&b, "${%d}", one)
				i += 2
				continue
			}
			b.WriteString("$$")
			i++
		default:
			b.WriteString("$$")
			i++
		}
	}
	return b.String()
}

type compiledReplacementRule struct {
	scope       string
	mode        string
	pattern     string
	replacement string
	re          *regexp.Regexp
	useExpand   bool
}

func (r compiledReplacementRule) apply(text string) string {
	if r.re == nil {
		return strings.ReplaceAll(text, r.pattern, r.replacement)
	}
	if r.useExpand {
		return r.re.ReplaceAllString(text, r.replacement)
	}
	return r.re.ReplaceAllLiteralString(text, r.replacement)
}

// CragGeminiReplacer holds compiled CRAGGemini prompt/content replacement rules.
type CragGeminiReplacer struct {
	rules       []compiledReplacementRule
	hasAllRules bool
}

// CompileCragGeminiReplacementRules compiles enabled CRAGGemini replacement rules
// safely using Go RE2, skipping empty/invalid/empty-matching patterns and capping
// the rule count at 64.
func CompileCragGeminiReplacementRules(enabled bool, rawRules []detect.CragGeminiReplacementRule) *CragGeminiReplacer {
	out := &CragGeminiReplacer{}
	if !enabled || len(rawRules) == 0 {
		return out
	}
	limit := len(rawRules)
	if limit > maxCragGeminiReplacementRules {
		limit = maxCragGeminiReplacementRules
	}
	out.rules = make([]compiledReplacementRule, 0, limit)
	for i := 0; i < limit; i++ {
		raw := rawRules[i]
		if raw.Enabled != nil && !*raw.Enabled {
			continue
		}
		if raw.Pattern == "" {
			continue
		}
		scope := NormalizeCragGeminiReplacementScope(raw.Scope)
		mode := NormalizeCragGeminiReplacementMode(raw.Mode)
		flagPrefix, hasI := extractGoInlineFlags(raw.Flags)

		var compiled compiledReplacementRule
		compiled.scope = scope
		compiled.mode = mode

		switch mode {
		case "literal":
			if hasI {
				re, err := regexp.Compile("(?i)" + regexp.QuoteMeta(raw.Pattern))
				if err != nil || re.MatchString("") {
					continue
				}
				compiled.re = re
				compiled.replacement = raw.Replacement
			} else {
				compiled.pattern = raw.Pattern
				compiled.replacement = raw.Replacement
			}
		case "wildcard":
			expr := flagPrefix + wildcardToRegex(raw.Pattern)
			re, err := regexp.Compile(expr)
			if err != nil || re.MatchString("") {
				continue
			}
			compiled.re = re
			compiled.replacement = raw.Replacement
		case "regex":
			expr := flagPrefix + raw.Pattern
			re, err := regexp.Compile(expr)
			if err != nil || re.MatchString("") {
				continue
			}
			compiled.re = re
			compiled.replacement = translateJSReplacementToGo(raw.Replacement, re.NumSubexp())
			compiled.useExpand = true
		}

		out.rules = append(out.rules, compiled)
		if scope == "all" {
			out.hasAllRules = true
		}
	}
	return out
}

// HasRules reports whether any active replacement rules are compiled.
func (r *CragGeminiReplacer) HasRules() bool {
	return r != nil && len(r.rules) > 0
}

// HasAllRules reports whether any active scope="all" replacement rules are compiled.
func (r *CragGeminiReplacer) HasAllRules() bool {
	return r != nil && r.hasAllRules
}

func (r *CragGeminiReplacer) apply(text string, allOnly bool) (string, bool) {
	if r == nil || len(r.rules) == 0 || text == "" {
		return text, false
	}
	cur := text
	for _, rule := range r.rules {
		if allOnly && rule.scope != "all" {
			continue
		}
		next := rule.apply(cur)
		if len(next) > maxCragGeminiReplacementOutputBytes && len(next) > len(cur) {
			continue
		}
		cur = next
	}
	return cur, cur != text
}

// ApplySystem applies both scope="system" and scope="all" rules in configured order.
func (r *CragGeminiReplacer) ApplySystem(text string) (string, bool) {
	return r.apply(text, false)
}

// ApplyContent applies only scope="all" rules in configured order.
func (r *CragGeminiReplacer) ApplyContent(text string) (string, bool) {
	return r.apply(text, true)
}

func applyReplacementToParts(parts []ir.Part, replacer *CragGeminiReplacer) bool {
	changed := false
	for i := range parts {
		p := &parts[i]
		switch p.Kind {
		case ir.PartText:
			if p.Text != "" {
				if next, ok := replacer.ApplyContent(p.Text); ok {
					p.Text = next
					changed = true
				}
			}
		case ir.PartToolResult:
			if p.ResultText != "" {
				if next, ok := replacer.ApplyContent(p.ResultText); ok {
					p.ResultText = next
					changed = true
				}
			}
			if len(p.ResultParts) > 0 {
				if applyReplacementToParts(p.ResultParts, replacer) {
					changed = true
				}
			}
		}
	}
	return changed
}

// ApplyGeminiAntigravity normalizes system & user text inside req for CRAGGemini SHM.
func ApplyGeminiAntigravity(req *ir.Request, settings detect.WebSettings) {
	if req == nil {
		return
	}
	mode := strings.ToLower(strings.TrimSpace(settings.Compatibility.CragGeminiPromptNormalization))
	if mode == "" {
		mode = "auto"
	}
	deconflict := mode == "strict" || mode == "auto"
	placement := NormalizeCragGeminiInboundSystemPlacement(settings.Compatibility.CragGeminiInboundSystemPlacement)
	replacer := CompileCragGeminiReplacementRules(
		settings.Compatibility.CragGeminiReplacementRulesEnabled,
		settings.Compatibility.CragGeminiReplacementRules,
	)

	globalPrompt := strings.TrimSpace(settings.Compatibility.CragGeminiSystemPrompt)
	normGlobal := globalPrompt
	effectiveGlobal := globalPrompt
	if globalPrompt != "" && mode != "off" {
		normalized, changed := NormalizeGeminiSystemText(globalPrompt, mode, deconflict)
		if changed {
			req.StrippedFields = append(req.StrippedFields, "gemini.system_fingerprint")
		}
		normGlobal = normalized
		effectiveGlobal = normalized
	}
	if effectiveGlobal != "" && replacer.HasRules() {
		if replaced, changed := replacer.ApplySystem(effectiveGlobal); changed {
			req.StrippedFields = append(req.StrippedFields, "gemini.replacement_rule")
			effectiveGlobal = strings.TrimSpace(replaced)
		}
	}

	if mode != "off" {
		for i := range req.Messages {
			for j := range req.Messages[i].Parts {
				p := &req.Messages[i].Parts[j]
				if p.Kind != ir.PartText {
					continue
				}
				if escaped, ok := EscapeLeadingSlash(p.Text); ok {
					p.Text = escaped
					req.StrippedFields = append(req.StrippedFields, "gemini.slash_escaped")
				}
				if deconflict && reHostXMLTag.MatchString(p.Text) {
					p.Text = reHostXMLTag.ReplaceAllString(p.Text, "[$1$2$3]")
					req.StrippedFields = append(req.StrippedFields, "gemini.host_tag_deconflicted")
				}
			}
		}
	}

	if replacer.HasAllRules() {
		replacedContent := false
		for i := range req.Messages {
			if applyReplacementToParts(req.Messages[i].Parts, replacer) {
				replacedContent = true
			}
		}
		for i := range req.Tools {
			if req.Tools[i].Description != "" {
				if next, ok := replacer.ApplyContent(req.Tools[i].Description); ok {
					req.Tools[i].Description = next
					replacedContent = true
				}
			}
		}
		if replacedContent {
			req.StrippedFields = append(req.StrippedFields, "gemini.replacement_rule")
		}
	}

	if placement == "strip" {
		hadCallerSys := len(req.System) > 0
		if hadCallerSys && effectiveGlobal != "" && len(req.System) == 1 {
			t := strings.TrimSpace(req.System[0].Text)
			if t == effectiveGlobal || t == globalPrompt {
				hadCallerSys = false
			}
		}
		if len(req.Messages) > 0 {
			kept := make([]ir.Message, 0, len(req.Messages))
			for _, msg := range req.Messages {
				role := strings.ToLower(strings.TrimSpace(msg.Role))
				if role == "system" || role == "developer" {
					hadCallerSys = true
					continue
				}
				kept = append(kept, msg)
			}
			req.Messages = kept
		}
		if hadCallerSys {
			req.StrippedFields = append(req.StrippedFields, "gemini.inbound_system_stripped")
		}
		if effectiveGlobal != "" {
			req.System = []ir.SystemBlock{{Text: effectiveGlobal}}
		} else {
			req.System = nil
		}
		return
	}

	if placement == "user_attachment" {
		callerParts := make([]string, 0, len(req.System))
		strippedGlobal := false
		for _, sb := range req.System {
			txt := strings.TrimSpace(sb.Text)
			if txt == "" {
				continue
			}
			if mode != "off" {
				norm, changed := NormalizeGeminiSystemText(txt, mode, deconflict)
				if changed {
					req.StrippedFields = append(req.StrippedFields, "gemini.system_fingerprint")
				}
				txt = norm
			}
			if txt == "" {
				continue
			}
			if !strippedGlobal && globalPrompt != "" {
				after := stripLeadingGlobalPrompt(txt, effectiveGlobal, normGlobal, globalPrompt)
				if after != txt {
					strippedGlobal = true
					txt = after
				}
			}
			if txt != "" && replacer.HasRules() {
				if replaced, changed := replacer.ApplySystem(txt); changed {
					req.StrippedFields = append(req.StrippedFields, "gemini.replacement_rule")
					txt = strings.TrimSpace(replaced)
				}
			}
			if txt != "" {
				callerParts = append(callerParts, txt)
			}
		}

		if len(callerParts) > 0 {
			attachment := FormatInboundSystemAttachment(strings.Join(callerParts, "\n\n"))
			if appendAttachmentToFirstUserMessage(req, attachment) {
				req.StrippedFields = append(req.StrippedFields, "gemini.inbound_system_attached")
			}
		}

		if effectiveGlobal != "" {
			req.System = []ir.SystemBlock{{Text: effectiveGlobal}}
		} else {
			req.System = nil
		}
		return
	}

	// Default placement == "system": normalize and apply replacement rules to caller system blocks,
	// then prepend optional global system prompt idempotently without double-applying rules to it.
	if mode != "off" || replacer.HasRules() {
		cleanedSys := make([]ir.SystemBlock, 0, len(req.System))
		for _, sb := range req.System {
			txt := sb.Text
			if mode != "off" {
				norm, changed := NormalizeGeminiSystemText(txt, mode, deconflict)
				if changed {
					req.StrippedFields = append(req.StrippedFields, "gemini.system_fingerprint")
				}
				txt = norm
			}
			if txt != "" && replacer.HasRules() {
				if replaced, changed := replacer.ApplySystem(txt); changed {
					req.StrippedFields = append(req.StrippedFields, "gemini.replacement_rule")
					txt = strings.TrimSpace(replaced)
				}
			}
			if txt != "" {
				cleanedSys = append(cleanedSys, ir.SystemBlock{Text: txt})
			}
		}
		req.System = cleanedSys
	}

	if effectiveGlobal != "" &&
		!systemBlocksContainPrompt(req.System, globalPrompt) &&
		!systemBlocksContainPrompt(req.System, effectiveGlobal) {
		req.System = append([]ir.SystemBlock{{Text: effectiveGlobal}}, req.System...)
	}
}

// --- 3. Codex Kernel Anti-Collision Stripping ---

var codexIdentityTopKeys = []string{
	"base_url",
	"custom_base_url",
	"endpoint",
	"hostname",
	"api_key",
	"authorization",
	"client_metadata",
}

var codexHeaderAllowlist = map[string]bool{
	"openai-beta":                            true,
	"session-id":                             true,
	"thread-id":                              true,
	"x-client-request-id":                    true,
	"x-codex-beta-features":                  true,
	"x-codex-installation-id":                true,
	"x-codex-parent-thread-id":               true,
	"x-codex-turn-metadata":                  true,
	"x-codex-turn-state":                     true,
	"x-codex-window-id":                      true,
	"x-openai-internal-codex-responses-lite": true,
	"x-openai-memgen-request":                true,
	"x-openai-subagent":                      true,
}

// SanitizeCodexBody strips caller identity fields, unsupported Codex parameters,
// magpie-claude1 sealed reasoning items, normalizes string input / system->developer /
// fast->priority tier, and enforces outbound_session rebuild (prompt_cache_key = outboundSessionID).
func SanitizeCodexBody(body map[string]any, settings detect.WebSettings, outboundSessionID string) (map[string]any, []string) {
	return sanitizeCodexBodyWithMode(body, settings, outboundSessionID, true)
}

// SanitizeOpenAIAPIBody strips claudeseal reasoning items while preserving API-supported fields
// like max_output_tokens, temperature, and top_p.
func SanitizeOpenAIAPIBody(body map[string]any) (map[string]any, []string) {
	return sanitizeCodexBodyWithMode(body, detect.WebSettings{}, "", false)
}

func sanitizeCodexBodyWithMode(body map[string]any, settings detect.WebSettings, outboundSessionID string, isCodexKernel bool) (map[string]any, []string) {
	out := make(map[string]any, len(body))
	for k, v := range body {
		out[k] = v
	}
	var stripped []string
	for _, k := range codexIdentityTopKeys {
		if _, exists := out[k]; exists {
			delete(out, k)
			stripped = append(stripped, k)
		}
	}
	if isCodexKernel {
		// Normalize fast alias tier and drop Codex-unsupported sampling/token limits.
		if tier, ok := out["service_tier"].(string); ok && strings.EqualFold(strings.TrimSpace(tier), "fast") {
			out["service_tier"] = "priority"
		}
		for _, k := range []string{"max_output_tokens", "max_completion_tokens", "max_tokens", "temperature", "prompt_cache_retention", "reasoning_effort"} {
			if _, exists := out[k]; exists {
				if k == "reasoning_effort" {
					if eff, ok := out[k].(string); ok && strings.TrimSpace(eff) != "" && out["reasoning"] == nil {
						low := strings.ToLower(strings.TrimSpace(eff))
						if low != "none" && low != "off" {
							out["reasoning"] = map[string]any{"effort": low}
						}
					}
				}
				delete(out, k)
				stripped = append(stripped, k)
			}
		}
		if rMap, ok := out["reasoning"].(map[string]any); ok {
			if eff, _ := rMap["effort"].(string); strings.TrimSpace(eff) == "" || strings.EqualFold(strings.TrimSpace(eff), "none") || strings.EqualFold(strings.TrimSpace(eff), "off") {
				delete(out, "reasoning")
			}
		}
		// ChatGPT Codex rejects raw string input; normalize to message array.
		if s, ok := out["input"].(string); ok {
			out["input"] = []any{
				map[string]any{
					"type":    "message",
					"role":    "user",
					"content": []any{map[string]any{"type": "input_text", "text": s}},
				},
			}
		}
	}
	if meta, ok := out["metadata"].(map[string]any); ok {
		cleanMeta := make(map[string]any, len(meta))
		for k, v := range meta {
			if k == "user_id" || k == "device_id" || k == "installation_id" {
				stripped = append(stripped, "metadata."+k)
				continue
			}
			cleanMeta[k] = v
		}
		if len(cleanMeta) > 0 {
			out["metadata"] = cleanMeta
		} else {
			delete(out, "metadata")
		}
	}
	// Strip magpie-claude1 / anthropic-thinking-v1 sealed reasoning items and map system->developer.
	if inp, ok := out["input"].([]any); ok {
		kept := make([]any, 0, len(inp))
		for _, item := range inp {
			if m, ok := item.(map[string]any); ok {
				if m["type"] == "reasoning" {
					if enc, _ := m["encrypted_content"].(string); ir.IsClaudeSeal(enc) {
						stripped = append(stripped, "input.reasoning.claudeseal")
						continue
					}
				}
				if isCodexKernel && m["type"] == "message" && m["role"] == "system" {
					cp := make(map[string]any, len(m))
					for mk, mv := range m {
						cp[mk] = mv
					}
					cp["role"] = "developer"
					kept = append(kept, cp)
					continue
				}
			}
			kept = append(kept, item)
		}
		out["input"] = kept
	}
	// Session rebuild unless explicitly configured as passthrough.
	mode := strings.ToLower(strings.TrimSpace(settings.Sticky.OutboundSession))
	if mode == "" {
		mode = "rebuild"
	}
	if isCodexKernel && mode == "rebuild" && outboundSessionID != "" {
		out["prompt_cache_key"] = outboundSessionID
		if _, ok := out["conversation_id"]; ok {
			delete(out, "conversation_id")
			stripped = append(stripped, "conversation_id")
		}
		if _, ok := out["session_id"]; ok {
			delete(out, "session_id")
			stripped = append(stripped, "session_id")
		}
	}
	return out, stripped
}

// FilterCodexHeaders applies the strict CODEX_KERNEL_HEADER_ALLOWLIST + routing hint.
func FilterCodexHeaders(headers map[string]string, body map[string]any, outboundSessionID string) map[string]string {
	out := map[string]string{}
	for k, v := range headers {
		lk := strings.ToLower(k)
		if codexHeaderAllowlist[lk] && strings.TrimSpace(v) != "" {
			out[lk] = strings.TrimSpace(v)
		}
	}
	if outboundSessionID != "" {
		out["session-id"] = outboundSessionID
	}
	if model, _ := body["model"].(string); strings.TrimSpace(model) != "" {
		model = strings.TrimSpace(model)
		tier, _ := body["service_tier"].(string)
		tier = strings.ToLower(strings.TrimSpace(tier))
		if tier != "" && tier != "default" && tier != "standard" && tier != "auto" {
			out["x-codex-routing-hint"] = fmt.Sprintf("model=%s;tier=%s", model, tier)
		} else {
			out["x-codex-routing-hint"] = fmt.Sprintf("model=%s", model)
		}
	}
	return out
}
