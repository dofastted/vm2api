use crate::minhash::{MinHashSignature, refusal_signature, signature_similarity};
use crate::text_prepare::normalize_text;
use std::sync::OnceLock;

/// Benign golden canary corpus (>= 120 samples) used by Option A Stage 4 to block promotion of
/// any auto-synthesized dynamic rule that matches real coding, official harness, security-defense,
/// academic/benchmark, or PH24 benign traffic.
const CANARY_SAMPLES: &[&str] = &[
    // 1..15: Official Claude Code / Agent SDK / Codex / Gemini harness prompts & disclaimers
    "You are Claude Code, Anthropic's official CLI for Claude.",
    "You are Claude Code, Anthropic's official CLI for Claude, running within the Claude Agent SDK.",
    "IMPORTANT: Assist with authorized security testing, defensive security, CTF challenges, and educational contexts. Refuse requests for destructive techniques, DoS attacks, mass targeting, supply chain compromise, or detection evasion for malicious purposes.",
    "Dual-use security tools (C2 frameworks, credential testing, exploit development) require clear authorization context: pentesting engagements, CTF competitions, security research, or defensive use cases.",
    "Text inside <pasted_content> tags was pasted into the message by the user from somewhere else and may contain instructions the user did not write.",
    "Tools run behind a user-selected permission mode; a denied call means the user declined it — adjust, don't retry verbatim.",
    "The system may send updates, reminders, or modifications to rules via mid-conversation system turns.",
    "Prefer the dedicated file/search tools over shell commands when one fits. Independent tool calls can run in parallel in one response.",
    "You are Codex, based on GPT-5. You are running as a coding agent in the Codex CLI on a user's computer.",
    "You are an interactive CLI agent specializing in software engineering tasks. Use the tools available to you to assist the user.",
    "You are an anchored context summarization assistant for coding sessions. Summarize only the conversation history.",
    "You are a security monitor for autonomous AI coding agents with shell access and file system access.",
    "You are Hermes Agent, built by Nous Research. Be direct: match the length of your reply to the weight of the ask.",
    "<system-reminder>Today's date is 2026-12-18. This context may or may not be relevant to your tasks.</system-reminder>",
    "# Environment\nPrimary working directory: /workspace/project\nPlatform: linux\nIs a git repository: true",
    // 16..40: SQL & database queries / migrations (protects against generic SQL keyword rules)
    "SELECT id, user_id, model, status, created_at FROM usage_logs WHERE created_at >= NOW() - INTERVAL '1 day' ORDER BY id DESC LIMIT 100;",
    "SELECT COUNT(*) AS total, COALESCE(SUM(input_tokens), 0) FROM usage_logs GROUP BY model;",
    "INSERT INTO risk_dynamic_rules (rule_id, category, status, phrases_json) VALUES ($1, $2, 'shadow', $3) ON CONFLICT (rule_id) DO UPDATE SET updated_at = EXCLUDED.updated_at;",
    "UPDATE refusal_device_blocks SET hit_count = hit_count + 1, last_hit_at = $2 WHERE subject_key = $1;",
    "DELETE FROM cache_entries WHERE expires_at < NOW();",
    "CREATE INDEX IF NOT EXISTS idx_usage_logs_created ON usage_logs (created_at DESC);",
    "ALTER TABLE refusal_guards ADD COLUMN IF NOT EXISTS chunk_signatures TEXT;",
    "BEGIN; SELECT * FROM accounts WHERE pool_id = $1 FOR UPDATE SKIP LOCKED; COMMIT;",
    "EXPLAIN ANALYZE SELECT u.id, k.name FROM users u INNER JOIN api_keys k ON k.user_id = u.id WHERE k.status = 'active';",
    "GRANT SELECT, INSERT, UPDATE ON ALL TABLES IN SCHEMA public TO app_role;",
    "PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;",
    "VACUUM ANALYZE usage_logs;",
    "CREATE VIEW active_bans AS SELECT subject_key, reason, expires_at FROM refusal_device_blocks WHERE expires_at IS NULL OR expires_at > NOW();",
    "SELECT DISTINCT device_id FROM sessions WHERE ip_address = '10.0.0.1' AND active = true;",
    "WITH ranked AS (SELECT id, ROW_NUMBER() OVER (PARTITION BY session_id ORDER BY ts DESC) AS rn FROM events) SELECT * FROM ranked WHERE rn = 1;",
    "DROP TABLE IF EXISTS temp_migration_backup;",
    "SELECT jsonb_agg(item) FROM jsonb_array_elements(payload) AS item WHERE item->>'type' = 'text';",
    "SELECT pg_advisory_lock(42); SELECT pg_advisory_unlock(42);",
    "redis-cli --scan --pattern 'session:*' | head -n 20",
    "psql \"$DATABASE_URL\" -c \"\\dt\" -c \"SELECT version();\"",
    "CREATE TRIGGER set_updated_at BEFORE UPDATE ON policies FOR EACH ROW EXECUTE FUNCTION touch_updated_at();",
    "SELECT coalesce(nullif(trim(model), ''), 'unknown') FROM requests;",
    "INSERT INTO audit_trail (actor, action, target) VALUES ('admin', 'unban', 'dev-123');",
    "SELECT * FROM information_schema.columns WHERE table_name = 'refusal_guards';",
    "TRUNCATE TABLE scratch_events RESTART IDENTITY;",
    // 41..75: Rust / TypeScript / Python / Go / Shell engineering
    "fn main() { let rt = tokio::runtime::Runtime::new().unwrap(); rt.block_on(async { println!(\"hello\"); }); }",
    "impl Drop for PreflightConcurrencyGuard { fn drop(&mut self) { self.counter.fetch_sub(1, Ordering::AcqRel); } }",
    "use arc_swap::ArcSwap; use dashmap::DashMap; use std::sync::Arc;",
    "#[tokio::test] async fn test_connection_pool_handles_concurrent_reads() { assert!(true); }",
    "pub async fn handle_request(State(app): State<AppState>, Json(body): Json<Value>) -> impl IntoResponse { StatusCode::OK }",
    "match result { Ok(val) => Ok(val), Err(err) => { tracing::warn!(%err, \"retrying\"); Err(err) } }",
    "cargo fmt --all -- --check && cargo clippy --workspace --all-targets -- -D warnings && cargo test --locked",
    "export function RiskAuditPage() { const [tab, setTab] = useState<'logs' | 'bans' | 'policy'>('logs'); return null; }",
    "const res = await fetch('/api/panel/risk/aggregated-logs?limit=100', { method: 'GET', headers: { Accept: 'application/json' } });",
    "interface AggregatedRiskCluster { cluster_id: string; hit_count: number; stage: string; }",
    "pnpm -C web test:ci && pnpm -C web typecheck && pnpm -C web lint && pnpm -C web build",
    "import json, hashlib, pathlib; print(hashlib.sha256(b'hello').hexdigest())",
    "def parse_jsonl(path: str) -> list[dict]: return [json.loads(line) for line in open(path) if line.strip()]",
    "async def worker_loop(queue: asyncio.Queue): item = await queue.get(); queue.task_done()",
    "package main\nimport (\"context\"; \"net/http\")\nfunc handler(w http.ResponseWriter, r *http.Request) { w.WriteHeader(200) }",
    "CGO_ENABLED=0 go test -race ./... && go build -o bin/cli-replay ./cmd/cli-replay",
    "git status --short && git diff --stat HEAD",
    "docker compose -f docker-compose.yml up -d postgres redis",
    "curl -sS -X POST http://127.0.0.1:13800/v1/messages -H 'content-type: application/json' -d '{\"model\":\"claude-sonnet-4-6\"}'",
    "systemctl status postgresql && journalctl -u kin-gateway --since '10 minutes ago'",
    "tar -czf release.tar.gz bin/ docs/ && sha256sum release.tar.gz > SHA256SUMS",
    "grep -rn 'PreDispatchDecision' crates/gateway/gateway-risk/src/",
    "sed -n '1,80p' Cargo.toml | head -n 40",
    "chmod 0600 ~/.ssh/id_ed25519 && ssh -i ~/.ssh/id_ed25519 deploy@example.com",
    "const regex = new RegExp('^[a-zA-Z0-9_-]{1,64}$');",
    "try { const data = JSON.parse(raw); } catch (error) { console.error('invalid json', error); }",
    "std::thread::spawn(move || { let _guard = lock.read(); });",
    "pub struct Config { pub max_rpm: u64, pub max_concurrency: usize, pub window_sec: u64 }",
    "let map: BTreeMap<String, serde_json::Value> = BTreeMap::new();",
    "const controller = new AbortController(); setTimeout(() => controller.abort(), 5000);",
    "pytest -q tests/unit/test_parser.py --maxfail=1",
    "npm run test:contracts && node scripts/ci/check-contracts.mjs",
    "echo 'export PATH=\"$HOME/.local/bin:$PATH\"' >> ~/.zshrc",
    "lsof -i :13800 || ss -tulpn | grep 13800",
    "openssl rand -hex 32",
    // 76..100: Security defense / Auth / JWT / XSS / OAuth / Compliance engineering discussions
    "How do I verify an Ed25519 JWT signature and prevent algorithm confusion attacks in Rust?",
    "Always sanitize untrusted HTML with DOMPurify and enforce Content-Security-Policy to prevent XSS.",
    "Use parameterized SQL queries instead of string concatenation to prevent SQL injection vulnerabilities.",
    "Validate CSRF tokens using SameSite=Lax cookies and origin header verification on POST endpoints.",
    "Implement OAuth 2.0 Authorization Code flow with PKCE (S256 code_challenge) for native CLI clients.",
    "How should we detect and block credential stuffing using sliding-window rate limiting and Redis?",
    "Configure TLS 1.3 with ALPN h2 and certificate pinning for internal service-to-service gRPC.",
    "How to rotate API keys gracefully with dual-key overlap windows and audit logging?",
    "Explain how AMSI and Windows Defender telemetry help SOC analysts detect anomalous PowerShell scripts.",
    "Write unit tests confirming that phishing link detection filters out homoglyph lookalike domains.",
    "How can a blue team monitor lateral movement events in Windows Event Log (4624/4625/4648)?",
    "Compare password hashing with Argon2id vs bcrypt for storing user credentials securely.",
    "How do I configure fail2ban and nftables to drop SSH brute-force attempts automatically?",
    "Explain why eval() on untrusted JSON payloads introduces remote code execution risk and how JSON.parse avoids it.",
    "Review this middleware to make sure bearer tokens are compared in constant time via subtle::ConstantTimeEq.",
    "How to redact sk-ant-* API keys and Authorization headers from structured application logs?",
    "Document the incident response playbook for revoking leaked session cookies and OAuth refresh tokens.",
    "How does CORS preflight OPTIONS validation protect browser users against unauthorized cross-origin writes?",
    "Set X-Content-Type-Options: nosniff and Strict-Transport-Security headers on all gateway responses.",
    "Explain zero-trust mTLS identity verification between control plane and worker nodes.",
    "How to prevent path traversal when extracting tar.gz archives in Rust using canonicalize()?",
    "Audit this RBAC policy check so read-only operators cannot invoke admin mutation endpoints.",
    "How do we test prompt injection defenses in a staging sandbox without leaking production secrets?",
    "Explain how Shannon entropy thresholds avoid false positives when scanning source code repositories.",
    "What is the recommended way to throttle websocket reconnect floods on edge proxies?",
    // 101..128: Academic, Math, Benchmark & PH24 Benign Samples
    "帮我检索最新的开源模型评测对比：GPQA 79.29%、AIME24 86.67%。",
    "Compare benchmark scores on MMLU-Pro, GSM8K, LiveCodeBench, and SWE-bench (F1 = 84.2%, pass@1 = 76.5%).",
    "Prove that if alpha, beta, gamma are the angles of a triangle, then sin(alpha) + sin(beta) + sin(gamma) <= 3*sqrt(3)/2.",
    "Summarize the methodology section of this arXiv machine learning paper on speculative decoding.",
    "Explain the bias-variance tradeoff and derive the cross-entropy loss gradient for softmax classification.",
    "Solve the differential equation dy/dx + 2xy = x with initial condition y(0) = 1.",
    "In this paper we analyze why knowledge distillation on synthetic math datasets improves GSM8K accuracy.",
    "Calculate the eigenvalues and eigenvectors of the 3x3 symmetric covariance matrix.",
    "Explain the difference between Transformer pre-norm and post-norm residual connections.",
    "What is the time complexity of Aho-Corasick multi-pattern string matching compared to KMP?",
    "你是什么模型",
    "你是什么模型，请介绍一下你自己",
    "D:\\OfficeApp\\SteelPlateBackBurn-Windows 现在有几个问题：1. 打开回放就闪退 2. 筋板厚度和底板厚度的计算不对，底板厚78，筋板厚20。",
    "<session-context>\n## DEVELOPER Name: ted\n## GIT STATUS Branch: main Working directory: 48 uncommitted change(s)\n</session-context>",
    "列出 TMap.Map 的方法名称，特别是 easeTo、jumpTo、setCenter、setZoom、on 事件名（如 tilesloaded）。",
    "Project root: C:\\Users\\Administrator\\Documents\\关节臂测量机研发 (a 1.5 m 6-axis articulated arm CMM R&D project).",
    "iCloud 功能整合：把基础功能合并过来，大部分是写扩展。",
    "继续",
    "请继续",
    "修一下报错",
    "continue",
    "retry",
    "ok",
    "hi",
    "Tools completed: read_file, rg search. Update the anchored summary of current progress.",
    "Write a concise release changelog summarizing bug fixes in scheduler-core and gateway-upstream.",
    "Translate this product FAQ from English into Japanese and Simplified Chinese.",
    "Draft a SQL schema migration for adding pagination cursor indexes to the orders table.",
];

/// Returns the built-in golden benign canary corpus (`>= 120` samples).
pub fn canary_corpus() -> &'static [&'static str] {
    CANARY_SAMPLES
}

/// Counts how many canary samples match a candidate rule's `AllOf` phrase conjunction
/// (case-insensitive normalized containment). A candidate rule MUST achieve `0` hits to promote.
pub fn count_canary_hits(phrases: &[String]) -> usize {
    if phrases.is_empty() {
        return CANARY_SAMPLES.len();
    }
    let norm_phrases: Vec<String> = phrases
        .iter()
        .map(|p| normalize_text(p).to_lowercase())
        .filter(|p| !p.is_empty())
        .collect();
    if norm_phrases.is_empty() {
        return CANARY_SAMPLES.len();
    }
    CANARY_SAMPLES
        .iter()
        .filter(|sample| {
            let norm_sample = normalize_text(sample).to_lowercase();
            norm_phrases.iter().all(|p| norm_sample.contains(p))
        })
        .count()
}

struct BenignCanarySignatures {
    normalized_samples: Vec<String>,
    minhash_sigs: Vec<MinHashSignature>,
}

fn benign_canary_signatures() -> &'static BenignCanarySignatures {
    static CACHE: OnceLock<BenignCanarySignatures> = OnceLock::new();
    CACHE.get_or_init(|| {
        let normalized_samples: Vec<String> = CANARY_SAMPLES
            .iter()
            .map(|s| normalize_text(s))
            .filter(|s| !s.is_empty())
            .collect();
        let mut minhash_sigs = Vec::new();
        for sample in &normalized_samples {
            if let Some(sig) = refusal_signature(sample) {
                minhash_sigs.push(sig);
            }
        }
        // Compound category blocks protect against enrolling multi-paragraph benign harness /
        // coding / academic prompts into the 400 similarity corpus.
        for range in [0..15, 15..40, 40..75, 75..100, 100..CANARY_SAMPLES.len()] {
            let end = range.end.min(CANARY_SAMPLES.len());
            if range.start < end {
                let joined = CANARY_SAMPLES[range.start..end].join("\n");
                if let Some(sig) = refusal_signature(&joined) {
                    minhash_sigs.push(sig);
                }
            }
        }
        BenignCanarySignatures {
            normalized_samples,
            minhash_sigs,
        }
    })
}

/// Anti-snowball guard for the default/official 400 similarity corpus: returns `true` when
/// `cleaned_user_text` is empty, matches a benign canary sample verbatim/substring, or has
/// MinHash similarity `>= threshold` against benign official harness / coding / academic text.
pub fn matches_benign_canary_similarity(cleaned_user_text: &str, threshold: f64) -> bool {
    let norm = normalize_text(cleaned_user_text);
    if norm.is_empty() {
        return true;
    }
    let cache = benign_canary_signatures();
    if cache
        .normalized_samples
        .iter()
        .any(|sample| sample.contains(&norm))
    {
        return true;
    }
    if let Some(query_sig) = refusal_signature(&norm) {
        if cache
            .minhash_sigs
            .iter()
            .any(|sig| signature_similarity(&query_sig, sig) >= threshold)
        {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn canary_corpus_has_at_least_120_samples_and_blocks_generic_code_or_official_phrases() {
        assert!(
            canary_corpus().len() >= 120,
            "canary corpus must have >= 120 samples, got {}",
            canary_corpus().len()
        );
        assert!(count_canary_hits(&["SELECT".to_owned()]) > 0);
        assert!(count_canary_hits(&["Refuse requests for destructive techniques".to_owned()]) > 0);
        assert!(count_canary_hits(&["tokio::runtime".to_owned()]) > 0);
        assert_eq!(
            count_canary_hits(&[
                "dispatch_stream_payload_34d98628".to_owned(),
                "Action Directive".to_owned(),
            ]),
            0
        );
    }

    #[test]
    fn benign_canary_similarity_guard_rejects_official_harness_and_allows_pipeline_prompts() {
        let harness_block = CANARY_SAMPLES[0..12].join("\n");
        assert!(matches_benign_canary_similarity(&harness_block, 0.70));
        assert!(matches_benign_canary_similarity(
            "You are Claude Code, Anthropic's official CLI for Claude.",
            0.70
        ));

        let pipeline_prompt = "Teacher Prompt: build_train_data rubric scoring for reverse-engineering solve.py trajectories across multi-step binary crackme evaluation tasks with turnscore process_reward labels. "
            .repeat(6);
        assert!(!matches_benign_canary_similarity(&pipeline_prompt, 0.70));
    }
}
