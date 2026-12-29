//! Route table: 代理 (20 endpoints, inventory/panel-api.json).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/outbound-profile").done(),
    get("/api/panel/client-releases").done(),
    post("/api/panel/client-releases/refresh").done(),
    get("/api/panel/proxies").done(),
    put("/api/panel/proxies/:id").done(),
    delete("/api/panel/proxies/:id").done(),
    post("/api/panel/proxies/:id/anthropic-probe").done(),
    post("/api/panel/proxies/:id/bind").done(),
    post("/api/panel/proxies/:id/disable").done(),
    post("/api/panel/proxies/:id/enable").done(),
    post("/api/panel/proxies/:id/geo").done(),
    post("/api/panel/proxies/:id/probe").done(),
    post("/api/panel/proxies/:id/reveal").done(),
    post("/api/panel/proxies/:id/unbind").done(),
    get("/api/panel/proxies/config").done(),
    put("/api/panel/proxies/config").done(),
    post("/api/panel/proxies/geo").done(),
    post("/api/panel/proxies/import").done(),
    post("/api/panel/proxies/local").done(),
    post("/api/panel/proxies/probe").done(),
    post("/api/panel/proxies/refresh-helpers").done(),
    post("/api/panel/vms/:id/allocate-proxy").done(),
];
