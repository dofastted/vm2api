//! Route table: 日志 (11 endpoints, inventory/panel-api.json).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/request-logs").done(),
    get("/api/panel/request-logs/:id").done(),
    get("/api/panel/request-logs/:id/attempts").done(),
    get("/api/panel/request-logs/export").download().done(),
    get("/api/panel/request-logs/stats").done(),
    get("/api/panel/usage-logs").done(),
    get("/api/panel/usage-logs/stream").sse().done(),
    get("/api/panel/usage-logs/active-sessions").done(),
    get("/api/panel/usage-logs/filter-options").done(),
    get("/api/panel/usage-logs/overview").done(),
    get("/api/panel/usage-logs/session-suggestions").done(),
    get("/api/panel/usage-logs/summary").done(),
];
