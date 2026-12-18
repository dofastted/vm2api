//! Native Rust handlers for the `other` route group (5 routes):
//! - `OPTIONS *` (CORS preflight — exact parity with `src/lib/http/cors.mjs` + `src/server.mjs:2759`)
//! - `GET /` (dispatched in `proxy.rs` to `handle_leader_health`, matching `src/server.mjs:2870`)
//! - `GET /cc` (+ aliases `/cc/`, `/console`, `/console/`) -> `web/dist/index.html` or 404 console-not-found
//! - `POST /admin/models/refresh` (admin-gated via `vm2-panel`, returns live gateway model catalog)
//! - `GET /**` -> bounded LRU `WebDistServer` (`src/lib/http/web-dist.mjs` 1:1 port) + 404 fallback
//!
//! Static hosting never preempts `/v1`, `/v1beta`, `/health`, `/healthz`, `/api`, `/internal`,
//! `/admin`, `/`, or any API/panel/inference/WS route.

use crate::cp_routes::CpRoutesState;
use crate::cp_routes::codex_catalog::build_gateway_model_catalog;
use axum::Extension;
use axum::body::Body;
use axum::http::header::{self, HeaderMap, HeaderValue};
use axum::http::{Method as HttpMethod, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{MethodRouter, post};
use bytes::Bytes;
use flate2::Compression;
use flate2::write::GzEncoder;
use parking_lot::Mutex;
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use url::Url;
use vm2_crag::artifacts::sha256_hex;
use vm2_panel::body::read_json_body_or_empty;
use vm2_panel::response::json as panel_json;
use vm2_panel::routes::spec::Method;
use vm2_panel::state::PanelState;

/// Exact match with `src/lib/http/cors.mjs:4` (`CORS_ALLOW_HEADERS`).
pub const CORS_ALLOW_HEADERS: &str = "authorization, content-type, x-api-key, x-integration-token, x-goog-api-key, x-goog-api-client, anthropic-version, anthropic-beta, x-session-id, x-kin-rewrite, x-panel-token, x-request-id, x-kin-debug, x-kin-log, x-kin-vm, x-kin-backend, x-kin-queue, idempotency-key";

/// Exact match with `src/lib/http/cors.mjs:6` (`CORS_ALLOW_METHODS`).
pub const CORS_ALLOW_METHODS: &str = "GET,POST,OPTIONS,PUT,DELETE,PATCH";

const SKIP_PREFIXES: &[&str] = &[
    "/v1",
    "/v1beta",
    "/health",
    "/healthz",
    "/api",
    "/internal",
    "/admin",
];
const CONSOLE_ENTRIES: &[&str] = &["/cc", "/cc/", "/console", "/console/"];
const BROTLI_MIN_BYTES: usize = 1024;
const BROTLI_QUALITY: u32 = 4;
const SIDECAR_MTIME_SLACK_MS: i64 = 1_000;
const DEFAULT_MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
const DEFAULT_MAX_CACHE_ENTRIES: usize = 512;
const DEFAULT_MAX_SINGLE_ENTRY_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_HASHED_REVALIDATE_MS: i64 = 60_000;

/// Panel/admin-gated `other` routes mounted inside `vm2-panel` (`panel_app_with`).
pub fn panel_handlers() -> Vec<(Method, &'static str, MethodRouter<PanelState>)> {
    vec![(
        Method::Post,
        "/admin/models/refresh",
        post(admin_models_refresh),
    )]
}

/// `POST /admin/models/refresh` (`src/server.mjs:3099` + `panel-routes.mjs:2765`).
/// Admin role is enforced by `vm2-panel`'s gate middleware for all `/admin*` routes.
async fn admin_models_refresh(
    Extension(cp): Extension<Arc<CpRoutesState>>,
    body: Body,
) -> Response {
    let _ = read_json_body_or_empty(body, 4096).await;
    let catalog = build_gateway_model_catalog(&cp).await;
    cp.notify_topology_resync("admin_models_refresh", &["settings"]);
    panel_json(StatusCode::OK, &catalog)
}

// ---------------------------------------------------------------------------
// CORS Preflight (`OPTIONS *`) — 1:1 port of `src/lib/http/cors.mjs`

fn normalize_http_origin(value: &str) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidate = if trimmed.contains("://") {
        trimmed.to_owned()
    } else {
        format!("https://{trimmed}")
    };
    let parsed = Url::parse(&candidate).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    let origin = parsed.origin().ascii_serialization();
    if origin == "null" || origin.is_empty() {
        None
    } else {
        Some(origin)
    }
}

fn parse_panel_cors_origins(public_base_url: Option<&str>) -> HashSet<String> {
    let mut allowed = HashSet::new();
    if let Ok(raw) = std::env::var("PANEL_CORS_ORIGINS") {
        for piece in raw.split(|c: char| c.is_whitespace() || c == ',') {
            if let Some(origin) = normalize_http_origin(piece) {
                allowed.insert(origin);
            }
        }
    }
    if let Some(base) = public_base_url {
        if let Some(origin) = normalize_http_origin(base) {
            allowed.insert(origin);
        }
    } else if let Ok(base) = std::env::var("PUBLIC_BASE_URL").or_else(|_| std::env::var("BASE_URL"))
    {
        if let Some(origin) = normalize_http_origin(&base) {
            allowed.insert(origin);
        }
    }
    allowed
}

/// Populate CORS response headers matching `corsHeadersForRequest(req)`.
pub fn apply_cors_headers(
    req_headers: &HeaderMap,
    resp_headers: &mut HeaderMap,
    public_base_url: Option<&str>,
) {
    resp_headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static(CORS_ALLOW_HEADERS),
    );
    resp_headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(CORS_ALLOW_METHODS),
    );
    let origin = req_headers
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .unwrap_or("");
    if !origin.is_empty() {
        let allowed = parse_panel_cors_origins(public_base_url);
        if allowed.contains(origin) {
            if let Ok(val) = HeaderValue::from_str(origin) {
                resp_headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, val);
                resp_headers.insert(
                    header::ACCESS_CONTROL_ALLOW_CREDENTIALS,
                    HeaderValue::from_static("true"),
                );
                resp_headers.insert(header::VARY, HeaderValue::from_static("Origin"));
                return;
            }
        }
    }
    resp_headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
}

/// `OPTIONS *` (`src/server.mjs:2759`): `204 No Content` with CORS headers.
pub fn handle_options_preflight(
    req_headers: &HeaderMap,
    public_base_url: Option<&str>,
) -> Response {
    let mut resp = Response::new(Body::empty());
    *resp.status_mut() = StatusCode::NO_CONTENT;
    apply_cors_headers(req_headers, resp.headers_mut(), public_base_url);
    resp
}

/// Node `src/server.mjs:3566` final 404 JSON response with CORS headers.
pub fn server_not_found_response(
    path: &str,
    req_headers: &HeaderMap,
    public_base_url: Option<&str>,
) -> Response {
    let mut resp = (
        StatusCode::NOT_FOUND,
        axum::Json(json!({ "error": { "message": format!("not found: {path}") } })),
    )
        .into_response();
    apply_cors_headers(req_headers, resp.headers_mut(), public_base_url);
    resp
}

// ---------------------------------------------------------------------------
// Static Console & Asset Server (`web/dist`) — 1:1 port of `src/lib/http/web-dist.mjs`

/// Exact match with `shouldSkipWebDistPath(pathname)` (`src/lib/http/web-dist.mjs:79`).
pub fn should_skip_web_dist_path(pathname: &str) -> bool {
    if pathname.is_empty() || pathname == "/" {
        return true;
    }
    for prefix in SKIP_PREFIXES {
        if pathname == *prefix
            || (pathname.starts_with(prefix)
                && pathname.as_bytes().get(prefix.len()) == Some(&b'/'))
        {
            return true;
        }
    }
    false
}

/// Exact match with `isConsoleEntry(pathname)` (`src/lib/http/web-dist.mjs:282`).
pub fn is_console_entry(pathname: &str) -> bool {
    CONSOLE_ENTRIES.contains(&pathname)
}

fn decode_uri_component_strict(input: &str) -> Option<String> {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return None;
            }
            let hi = (bytes[i + 1] as char).to_digit(16)?;
            let lo = (bytes[i + 2] as char).to_digit(16)?;
            out.push(((hi << 4) | lo) as u8);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn relative_web_dist_path(pathname: &str) -> Option<String> {
    if is_console_entry(pathname) {
        return Some("index.html".to_owned());
    }
    let stripped = pathname.trim_start_matches('/');
    let decoded = decode_uri_component_strict(stripped)?;
    if decoded.is_empty() || decoded.contains('\0') || decoded.contains('\\') {
        return None;
    }
    for seg in decoded.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return None;
        }
    }
    Some(decoded)
}

fn mime_for_ext(ext: &str) -> &'static str {
    match ext {
        ".css" => "text/css; charset=utf-8",
        ".html" => "text/html; charset=utf-8",
        ".ico" => "image/x-icon",
        ".js" => "text/javascript; charset=utf-8",
        ".json" | ".map" => "application/json; charset=utf-8",
        ".png" => "image/png",
        ".svg" => "image/svg+xml",
        ".txt" => "text/plain; charset=utf-8",
        ".woff" => "font/woff",
        ".woff2" => "font/woff2",
        _ => "application/octet-stream",
    }
}

fn is_compressible_ext(ext: &str) -> bool {
    matches!(
        ext,
        ".css" | ".html" | ".js" | ".json" | ".map" | ".svg" | ".txt"
    )
}

fn cache_control_for(rel: &str, ext: &str) -> &'static str {
    if ext == ".html" {
        "no-cache"
    } else if rel.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "public, max-age=86400"
    }
}

fn ext_lower(rel: &str) -> String {
    Path::new(rel)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default()
}

fn mtime_ms_of(meta: &std::fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn normalize_weak_etag(tag: &str) -> &str {
    let trimmed = tag.trim();
    if let Some(rest) = trimmed
        .strip_prefix("W/")
        .or_else(|| trimmed.strip_prefix("w/"))
    {
        rest.trim()
    } else {
        trimmed
    }
}

fn if_none_match_matches(header_val: Option<&str>, etag: &str) -> bool {
    let Some(raw) = header_val.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    if raw == "*" {
        return true;
    }
    let target = normalize_weak_etag(etag);
    for part in raw.split(',') {
        let token = part.trim();
        if token.is_empty() {
            continue;
        }
        if token == "*" || normalize_weak_etag(token) == target {
            return true;
        }
    }
    false
}

/// RFC 9110 §12.5.3 `Accept-Encoding` negotiation (1:1 port of `respond.mjs:negotiateEncoding`).
fn negotiate_encoding(
    header_val: Option<&str>,
    available: &[&'static str],
) -> Option<&'static str> {
    let raw = header_val?.trim();
    if raw.is_empty() || available.is_empty() {
        return None;
    }
    let mut explicit: HashMap<String, f64> = HashMap::new();
    let mut wildcard_q: Option<f64> = None;

    for part in raw.split(',') {
        let trimmed = part.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut iter = trimmed.split(';');
        let enc_raw = iter.next().unwrap_or("").trim().to_ascii_lowercase();
        let enc = if enc_raw == "x-gzip" {
            "gzip".to_owned()
        } else {
            enc_raw
        };
        if enc.is_empty() {
            continue;
        }
        let mut q: f64 = 1.0;
        let mut valid_q = true;
        for param in iter {
            let Some((k, v)) = param.split_once('=') else {
                continue;
            };
            if k.trim().eq_ignore_ascii_case("q") {
                let v = v.trim();
                let ok_syntax = parse_rfc_qvalue(v);
                match ok_syntax {
                    Some(parsed) => q = parsed,
                    None => {
                        valid_q = false;
                        break;
                    }
                }
            }
        }
        if !valid_q {
            continue;
        }
        if enc == "*" {
            if wildcard_q.is_none_or(|prev| q > prev) {
                wildcard_q = Some(q);
            }
        } else if enc == "identity" || available.contains(&enc.as_str()) {
            let entry = explicit.entry(enc).or_insert(-1.0);
            if q > *entry {
                *entry = q;
            }
        }
    }

    let mut best: Option<&'static str> = None;
    let mut best_q = 0.0;
    for &candidate in available {
        let q = explicit
            .get(candidate)
            .copied()
            .unwrap_or_else(|| wildcard_q.unwrap_or(0.0));
        if q > best_q {
            best = Some(candidate);
            best_q = q;
        }
    }
    if best.is_some() && explicit.get("identity").is_some_and(|&id_q| id_q > best_q) {
        return None;
    }
    best
}

fn parse_rfc_qvalue(s: &str) -> Option<f64> {
    if s == "0" || s == "1" {
        return s.parse::<f64>().ok();
    }
    if let Some(frac) = s.strip_prefix("0.") {
        if !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()) {
            return s.parse::<f64>().ok();
        }
    } else if let Some(frac) = s.strip_prefix("1.") {
        if !frac.is_empty() && frac.bytes().all(|b| b == b'0') {
            return Some(1.0);
        }
    }
    None
}

#[derive(Clone)]
struct CachedAsset {
    body: Bytes,
    br: Option<Bytes>,
    gzip: Option<Bytes>,
    bytes: usize,
    mtime_ms: i64,
    size: u64,
    checked_at: i64,
    etag: String,
    content_type: &'static str,
    cache_control: &'static str,
}

struct LruAssetCache {
    map: HashMap<String, CachedAsset>,
    order: VecDeque<String>,
    total_bytes: usize,
}

impl LruAssetCache {
    fn new() -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
        }
    }

    fn get(&mut self, key: &str) -> Option<CachedAsset> {
        let item = self.map.get(key)?.clone();
        self.touch(key);
        Some(item)
    }

    fn update_checked_at(&mut self, key: &str, checked_at: i64) {
        if let Some(entry) = self.map.get_mut(key) {
            entry.checked_at = checked_at;
        }
        self.touch(key);
    }

    fn touch(&mut self, key: &str) {
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.to_owned());
    }

    fn remove(&mut self, key: &str) {
        if let Some(old) = self.map.remove(key) {
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes);
            if let Some(pos) = self.order.iter().position(|k| k == key) {
                self.order.remove(pos);
            }
        }
    }

    fn insert(&mut self, key: String, entry: CachedAsset) {
        self.remove(&key);
        let single_cap = DEFAULT_MAX_SINGLE_ENTRY_BYTES.min(DEFAULT_MAX_CACHE_BYTES);
        if entry.bytes == 0 || entry.bytes > single_cap {
            return;
        }
        while self.map.len() >= DEFAULT_MAX_CACHE_ENTRIES
            || self.total_bytes.saturating_add(entry.bytes) > DEFAULT_MAX_CACHE_BYTES
        {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.map.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(removed.bytes);
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(entry.bytes);
        self.order.push_back(key.clone());
        self.map.insert(key, entry);
    }
}

/// Bounded LRU static console / asset server matching `src/lib/http/web-dist.mjs`.
pub struct WebDistServer {
    dist_dir: PathBuf,
    public_base_url: Option<String>,
    cache: Mutex<LruAssetCache>,
}

impl WebDistServer {
    pub fn new(project_root: &Path, public_base_url: Option<String>) -> Self {
        Self {
            dist_dir: project_root.join("web").join("dist"),
            public_base_url,
            cache: Mutex::new(LruAssetCache::new()),
        }
    }

    /// Try serving a static file from `web/dist` for `GET`/`HEAD` requests.
    ///
    /// Returns:
    /// - `Some(resp)` if a `web/dist` file matched (`200`/`304`), OR if the path is a console
    ///   entry (`/cc`, `/cc/`, `/console`, `/console/`) and `index.html` is absent (`404` with
    ///   exact Node message `"console not found; run pnpm -C web build"`).
    /// - `None` if skipped or no file exists on disk (allowing inference routes like `GET /models`
    ///   to run unhindered before any catch-all 404).
    pub async fn try_serve(
        &self,
        method: &HttpMethod,
        pathname: &str,
        req_headers: &HeaderMap,
    ) -> Option<Response> {
        if *method != HttpMethod::GET && *method != HttpMethod::HEAD {
            return None;
        }
        if should_skip_web_dist_path(pathname) {
            return None;
        }
        let rel = match relative_web_dist_path(pathname) {
            Some(r) => r,
            None => {
                if is_console_entry(pathname) {
                    return Some(self.console_not_found(req_headers));
                }
                return None;
            }
        };
        let Some(entry) = self.resolve_entry(&rel).await else {
            if is_console_entry(pathname) {
                return Some(self.console_not_found(req_headers));
            }
            return None;
        };

        let mut available: Vec<&'static str> = Vec::with_capacity(2);
        if entry.br.is_some() {
            available.push("br");
        }
        if entry.gzip.is_some() {
            available.push("gzip");
        }

        let inm = req_headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok());
        if if_none_match_matches(inm, &entry.etag) {
            let mut resp = Response::new(Body::empty());
            *resp.status_mut() = StatusCode::NOT_MODIFIED;
            Self::stamp_asset_headers(resp.headers_mut(), &entry, !available.is_empty());
            return Some(resp);
        }

        let is_head = *method == HttpMethod::HEAD;
        let accept_enc = req_headers
            .get(header::ACCEPT_ENCODING)
            .and_then(|v| v.to_str().ok());
        let chosen = if available.is_empty() {
            None
        } else {
            negotiate_encoding(accept_enc, &available)
        };

        let (payload, content_encoding): (&Bytes, Option<&'static str>) = match chosen {
            Some("br") if entry.br.is_some() => (entry.br.as_ref().unwrap(), Some("br")),
            Some("gzip") if entry.gzip.is_some() => (entry.gzip.as_ref().unwrap(), Some("gzip")),
            _ => (&entry.body, None),
        };

        let body = if is_head {
            Body::empty()
        } else {
            Body::from(payload.clone())
        };
        let mut resp = Response::new(body);
        *resp.status_mut() = StatusCode::OK;
        let headers = resp.headers_mut();
        Self::stamp_asset_headers(headers, &entry, !available.is_empty());
        if let Some(enc) = content_encoding {
            headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static(enc));
        }
        if let Ok(len_val) = HeaderValue::from_str(&payload.len().to_string()) {
            headers.insert(header::CONTENT_LENGTH, len_val);
        }
        Some(resp)
    }

    fn console_not_found(&self, req_headers: &HeaderMap) -> Response {
        let mut resp = (
            StatusCode::NOT_FOUND,
            axum::Json(json!({
                "error": { "message": "console not found; run pnpm -C web build" }
            })),
        )
            .into_response();
        apply_cors_headers(
            req_headers,
            resp.headers_mut(),
            self.public_base_url.as_deref(),
        );
        resp
    }

    fn stamp_asset_headers(headers: &mut HeaderMap, entry: &CachedAsset, has_compressed: bool) {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static(entry.content_type),
        );
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(entry.cache_control),
        );
        if let Ok(etag_val) = HeaderValue::from_str(&entry.etag) {
            headers.insert(header::ETAG, etag_val);
        }
        if has_compressed {
            headers.insert(header::VARY, HeaderValue::from_static("Accept-Encoding"));
        }
    }

    async fn resolve_entry(&self, rel: &str) -> Option<CachedAsset> {
        let full_path = self.dist_dir.join(rel);
        let is_hashed = rel.starts_with("assets/");
        let now = now_ms();

        let cached = self.cache.lock().get(rel);
        if let Some(hit) = cached {
            if is_hashed && now.saturating_sub(hit.checked_at) < DEFAULT_HASHED_REVALIDATE_MS {
                return Some(hit);
            }
            match tokio::fs::metadata(&full_path).await {
                Ok(meta) if meta.is_file() => {
                    if mtime_ms_of(&meta) == hit.mtime_ms && meta.len() == hit.size {
                        self.cache.lock().update_checked_at(rel, now);
                        return Some(hit);
                    }
                    let loaded = self.load_from_disk(&full_path, rel, Some(meta)).await;
                    let mut guard = self.cache.lock();
                    match loaded {
                        Some(ref entry) => guard.insert(rel.to_owned(), entry.clone()),
                        None => guard.remove(rel),
                    }
                    return loaded;
                }
                _ => {
                    self.cache.lock().remove(rel);
                    return None;
                }
            }
        }

        let loaded = self.load_from_disk(&full_path, rel, None).await;
        if let Some(ref entry) = loaded {
            self.cache.lock().insert(rel.to_owned(), entry.clone());
        }
        loaded
    }

    async fn load_from_disk(
        &self,
        full_path: &Path,
        rel: &str,
        known_meta: Option<std::fs::Metadata>,
    ) -> Option<CachedAsset> {
        let real_root = tokio::fs::canonicalize(&self.dist_dir).await.ok()?;
        let meta = match known_meta {
            Some(m) => m,
            None => tokio::fs::metadata(full_path).await.ok()?,
        };
        if !meta.is_file() {
            return None;
        }
        let real_full = tokio::fs::canonicalize(full_path).await.ok()?;
        if !real_full.starts_with(&real_root) || real_full == real_root {
            return None;
        }
        let raw_vec = tokio::fs::read(&real_full).await.ok()?;
        let raw_len = raw_vec.len();
        let src_mtime = mtime_ms_of(&meta);
        let src_size = meta.len();

        let ext = ext_lower(rel);
        let hash = sha256_hex(&raw_vec);
        let short_hash = &hash[..16.min(hash.len())];
        let etag = format!("W/\"{short_hash}-{raw_len}\"");

        let mut br: Option<Bytes> = None;
        let mut gzip: Option<Bytes> = None;

        if is_compressible_ext(&ext) && raw_len > 0 {
            let br_sidecar = PathBuf::from(format!("{}.br", full_path.display()));
            let gz_sidecar = PathBuf::from(format!("{}.gz", full_path.display()));
            let (side_br, side_gz) = tokio::join!(
                read_sidecar_if_fresh(&br_sidecar, &real_root, src_mtime, raw_len),
                read_sidecar_if_fresh(&gz_sidecar, &real_root, src_mtime, raw_len),
            );
            if let Some(b) = side_br {
                br = Some(b);
            } else if raw_len > BROTLI_MIN_BYTES {
                let mut out = Vec::new();
                let ok = {
                    let mut w = brotli::CompressorWriter::new(&mut out, 4096, BROTLI_QUALITY, 22);
                    w.write_all(&raw_vec).and_then(|_| w.flush()).is_ok()
                };
                if ok && !out.is_empty() && out.len() < raw_len {
                    br = Some(Bytes::from(out));
                }
            }

            if let Some(g) = side_gz {
                gzip = Some(g);
            } else {
                let mut enc = GzEncoder::new(Vec::new(), Compression::new(6));
                if enc.write_all(&raw_vec).is_ok() {
                    if let Ok(out) = enc.finish() {
                        if !out.is_empty() && out.len() < raw_len {
                            gzip = Some(Bytes::from(out));
                        }
                    }
                }
            }
        }

        let total_bytes =
            raw_len + br.as_ref().map_or(0, Bytes::len) + gzip.as_ref().map_or(0, Bytes::len);

        Some(CachedAsset {
            body: Bytes::from(raw_vec),
            br,
            gzip,
            bytes: total_bytes,
            mtime_ms: src_mtime,
            size: src_size,
            checked_at: now_ms(),
            etag,
            content_type: mime_for_ext(&ext),
            cache_control: cache_control_for(rel, &ext),
        })
    }
}

async fn read_sidecar_if_fresh(
    sidecar_path: &Path,
    real_root: &Path,
    source_mtime_ms: i64,
    raw_len: usize,
) -> Option<Bytes> {
    let meta = tokio::fs::metadata(sidecar_path).await.ok()?;
    if !meta.is_file() || meta.len() == 0 || (meta.len() as usize) >= raw_len {
        return None;
    }
    if mtime_ms_of(&meta).saturating_add(SIDECAR_MTIME_SLACK_MS) < source_mtime_ms {
        return None;
    }
    let real_sidecar = tokio::fs::canonicalize(sidecar_path).await.ok()?;
    if !real_sidecar.starts_with(real_root) || real_sidecar == real_root {
        return None;
    }
    let data = tokio::fs::read(&real_sidecar).await.ok()?;
    if data.is_empty() || data.len() >= raw_len {
        return None;
    }
    Some(Bytes::from(data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt as _;

    struct TempDist {
        root: PathBuf,
    }

    impl TempDist {
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!(
                "kin-other-routes-{name}-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4().simple()
            ));
            std::fs::create_dir_all(root.join("web").join("dist").join("assets")).unwrap();
            Self { root }
        }

        fn write(&self, rel: &str, content: &[u8]) -> PathBuf {
            let p = self.root.join("web").join("dist").join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(&p, content).unwrap();
            p
        }
    }

    impl Drop for TempDist {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[tokio::test]
    async fn web_dist_html_uses_no_cache_with_304_and_hashed_assets_stay_immutable() {
        let tmp = TempDist::new("cache-headers");
        let index_html = b"<!doctype html><html><body><div id=\"root\"></div></body></html>";
        let asset_js = b"console.log('hello-hashed-asset');";
        let favicon_svg = b"<svg xmlns=\"http://www.w3.org/2000/svg\"></svg>";
        tmp.write("index.html", index_html);
        tmp.write("assets/app-abc12345.js", asset_js);
        tmp.write("favicon.svg", favicon_svg);

        let srv = WebDistServer::new(&tmp.root, None);

        let mut html_etag = None::<String>;
        for path in ["/index.html", "/cc", "/cc/", "/console", "/console/"] {
            let resp = srv
                .try_serve(&HttpMethod::GET, path, &HeaderMap::new())
                .await
                .unwrap_or_else(|| panic!("expected response for {path}"));
            assert_eq!(resp.status(), StatusCode::OK, "GET {path}");
            assert_eq!(
                resp.headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-cache"),
                "GET {path} Cache-Control"
            );
            assert_eq!(
                resp.headers()
                    .get(header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some("text/html; charset=utf-8"),
                "GET {path} Content-Type"
            );
            let etag = resp
                .headers()
                .get(header::ETAG)
                .and_then(|v| v.to_str().ok())
                .expect("html response must carry ETag")
                .to_owned();
            assert!(etag.starts_with("W/\""), "unexpected ETag format: {etag}");
            if let Some(ref first) = html_etag {
                assert_eq!(&etag, first, "all console HTML entries share index ETag");
            } else {
                html_etag = Some(etag.clone());
            }
            let body = resp.into_body().collect().await.unwrap().to_bytes();
            assert_eq!(body.as_ref(), index_html);

            let mut inm_headers = HeaderMap::new();
            inm_headers.insert(header::IF_NONE_MATCH, HeaderValue::from_str(&etag).unwrap());
            let not_mod = srv
                .try_serve(&HttpMethod::GET, path, &inm_headers)
                .await
                .unwrap_or_else(|| panic!("expected 304 response for {path}"));
            assert_eq!(not_mod.status(), StatusCode::NOT_MODIFIED, "304 {path}");
            assert_eq!(
                not_mod
                    .headers()
                    .get(header::CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some("no-cache"),
                "304 {path} Cache-Control"
            );
            assert_eq!(
                not_mod
                    .headers()
                    .get(header::ETAG)
                    .and_then(|v| v.to_str().ok()),
                Some(etag.as_str()),
                "304 {path} ETag"
            );
            let empty_body = not_mod.into_body().collect().await.unwrap().to_bytes();
            assert!(empty_body.is_empty(), "304 {path} must have empty body");
        }

        // Mismatched If-None-Match falls back to 200 OK with full body.
        let mut stale_headers = HeaderMap::new();
        stale_headers.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_static("W/\"0000000000000000-1\""),
        );
        let miss_resp = srv
            .try_serve(&HttpMethod::GET, "/cc", &stale_headers)
            .await
            .unwrap();
        assert_eq!(miss_resp.status(), StatusCode::OK);
        assert_eq!(
            miss_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("no-cache")
        );

        // Hashed asset keeps immutable long-term cache and also supports 304.
        let asset_resp = srv
            .try_serve(
                &HttpMethod::GET,
                "/assets/app-abc12345.js",
                &HeaderMap::new(),
            )
            .await
            .unwrap();
        assert_eq!(asset_resp.status(), StatusCode::OK);
        assert_eq!(
            asset_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=31536000, immutable")
        );
        let asset_etag = asset_resp
            .headers()
            .get(header::ETAG)
            .and_then(|v| v.to_str().ok())
            .unwrap()
            .to_owned();
        let mut asset_inm = HeaderMap::new();
        asset_inm.insert(
            header::IF_NONE_MATCH,
            HeaderValue::from_str(&asset_etag).unwrap(),
        );
        let asset_304 = srv
            .try_serve(&HttpMethod::GET, "/assets/app-abc12345.js", &asset_inm)
            .await
            .unwrap();
        assert_eq!(asset_304.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            asset_304
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=31536000, immutable")
        );

        // Unhashed root static assets keep 1-day public cache.
        let svg_resp = srv
            .try_serve(&HttpMethod::GET, "/favicon.svg", &HeaderMap::new())
            .await
            .unwrap();
        assert_eq!(svg_resp.status(), StatusCode::OK);
        assert_eq!(
            svg_resp
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some("public, max-age=86400")
        );
    }

    #[tokio::test]
    async fn web_dist_prefers_fresh_smaller_sidecars_and_ignores_oversized_ones() {
        let tmp = TempDist::new("sidecars");
        // Small raw payload (< BROTLI_MIN_BYTES) so runtime fallback would not create br,
        // proving the precompressed .br sidecar was picked up from disk.
        let raw_js =
            b"export const v = 'repeated-repeated-repeated-repeated-repeated-repeated-repeated';";
        let side_br = b"br-side";
        let side_gz = b"gz-side";
        tmp.write("assets/chunk-1111.js", raw_js);
        tmp.write("assets/chunk-1111.js.br", side_br);
        tmp.write("assets/chunk-1111.js.gz", side_gz);

        // Oversized sidecar (>= raw_len) must be ignored.
        let tiny_raw = b"ok";
        tmp.write("assets/tiny-2222.js", tiny_raw);
        tmp.write("assets/tiny-2222.js.br", b"bigger-than-raw");
        tmp.write("assets/tiny-2222.js.gz", b"bigger-than-raw");

        let srv = WebDistServer::new(&tmp.root, None);

        let mut br_req = HeaderMap::new();
        br_req.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("br, gzip"),
        );
        let br_resp = srv
            .try_serve(&HttpMethod::GET, "/assets/chunk-1111.js", &br_req)
            .await
            .unwrap();
        assert_eq!(
            br_resp
                .headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("br")
        );
        assert_eq!(
            br_resp
                .headers()
                .get(header::VARY)
                .and_then(|v| v.to_str().ok()),
            Some("Accept-Encoding")
        );
        assert_eq!(
            br_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            side_br
        );

        let mut gz_req = HeaderMap::new();
        gz_req.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("gzip"));
        let gz_resp = srv
            .try_serve(&HttpMethod::GET, "/assets/chunk-1111.js", &gz_req)
            .await
            .unwrap();
        assert_eq!(
            gz_resp
                .headers()
                .get(header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        assert_eq!(
            gz_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            side_gz
        );

        let tiny_resp = srv
            .try_serve(&HttpMethod::GET, "/assets/tiny-2222.js", &br_req)
            .await
            .unwrap();
        assert!(tiny_resp.headers().get(header::CONTENT_ENCODING).is_none());
        assert_eq!(
            tiny_resp
                .into_body()
                .collect()
                .await
                .unwrap()
                .to_bytes()
                .as_ref(),
            tiny_raw
        );
    }
}
