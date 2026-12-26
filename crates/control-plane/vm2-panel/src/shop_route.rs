//! CRAG shop route classification, ported from `src/lib/admin/crag-shop.mjs:23-28,115-169`
//! (`cragShopRoute`, `geminiCragShopRoute`, `isCragShopPath`, `isGeminiCragShopPath`,
//! `isCragDeviceShopPath`). Used by the ACL and by the auth layer (buyer sessions).

use regex::Regex;
use std::sync::LazyLock;

pub const ROOT: &str = "/api/panel/crag-shop";
pub const GEMINI_ROOT: &str = "/api/panel/gemini/crag-shop";
pub const DEVICE_ROOT: &str = "/api/panel/crag-shop/device";

static ORDER_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^/api/panel/crag-shop(?:/device)?/orders/([^/]+)(/(?:claim|resume|cancel|apply|apply-renewal|retry-activation|recover))?$",
    )
    .expect("order path regex")
});

static GEMINI_ORDER_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^/api/panel/gemini/crag-shop/orders/([^/]+)(/(?:claim|resume|cancel|apply-renewal|retry-activation))?$",
    )
    .expect("gemini order path regex")
});

/// `isCragShopPath`.
pub fn is_crag_shop_path(pathname: &str) -> bool {
    pathname == ROOT || pathname.starts_with("/api/panel/crag-shop/")
}

/// `isGeminiCragShopPath`.
pub fn is_gemini_crag_shop_path(pathname: &str) -> bool {
    pathname == GEMINI_ROOT || pathname.starts_with("/api/panel/gemini/crag-shop/")
}

/// `isCragDeviceShopPath`.
pub fn is_crag_device_shop_path(pathname: &str) -> bool {
    pathname.starts_with("/api/panel/crag-shop/device/")
}

/// `geminiCragShopRoute(method, pathname)`; `method` must already be the request method string.
pub fn gemini_crag_shop_route(method: &str, pathname: &str) -> Option<&'static str> {
    if method == "GET" && pathname == "/api/panel/gemini/crag-shop/plans" {
        return Some("plans");
    }
    if method == "GET" && pathname == "/api/panel/gemini/crag-shop/access-pass" {
        return Some("access-pass");
    }
    if method == "POST" && pathname == "/api/panel/gemini/crag-shop/quote" {
        return Some("quote");
    }
    if pathname == "/api/panel/gemini/crag-shop/orders" {
        return match method {
            "GET" => Some("list"),
            "POST" => Some("create"),
            _ => None,
        };
    }
    let caps = GEMINI_ORDER_PATH.captures(pathname)?;
    if let Some(action) = caps.get(2) {
        if method != "POST" {
            return None;
        }
        return Some(static_action(&action.as_str()[1..]));
    }
    if method == "GET" {
        Some("status")
    } else {
        None
    }
}

/// `cragShopRoute(method, pathname)`.
pub fn crag_shop_route(method: &str, pathname: &str) -> Option<&'static str> {
    let device = is_crag_device_shop_path(pathname);
    let root = if device { DEVICE_ROOT } else { ROOT };
    let rest = pathname.strip_prefix(root);
    if method == "GET" && rest == Some("/plans") {
        return Some("plans");
    }
    if !device && method == "GET" && rest == Some("/access-pass") {
        return Some("access-pass");
    }
    if !device && method == "GET" && rest == Some("/activation-targets") {
        return Some("activation-targets");
    }
    if !device && method == "GET" && rest == Some("/slots") {
        return Some("slots");
    }
    if method == "POST" && rest == Some("/quote") {
        return Some("quote");
    }
    if rest == Some("/orders") {
        return match method {
            "GET" => Some("list"),
            "POST" => Some("create"),
            _ => None,
        };
    }
    if let Some(caps) = ORDER_PATH.captures(pathname) {
        if let Some(action) = caps.get(2) {
            let action = &action.as_str()[1..];
            if method != "POST" {
                return None;
            }
            let allowed = action == "resume"
                || action == "cancel"
                || if device {
                    action == "apply" || action == "recover" || action == "claim"
                } else {
                    action != "apply" && action != "recover"
                };
            return if allowed {
                Some(static_action(action))
            } else {
                None
            };
        }
        return if method == "GET" {
            Some("status")
        } else {
            None
        };
    }
    None
}

fn static_action(action: &str) -> &'static str {
    match action {
        "claim" => "claim",
        "resume" => "resume",
        "cancel" => "cancel",
        "apply" => "apply",
        "apply-renewal" => "apply-renewal",
        "retry-activation" => "retry-activation",
        "recover" => "recover",
        _ => "unknown",
    }
}
