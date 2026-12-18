//! Route table: 设置 (10 endpoints, inventory/panel-api.json).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    post("/api/panel/anthropic/brand-sanitizer/preview").done(),
    get("/api/panel/model-policy").done(),
    put("/api/panel/model-policy").done(),
    post("/api/panel/model-policy/reset").done(),
    post("/api/panel/model-policy/sync-codex").done(),
    post("/api/panel/model-policy/sync-gemini").done(),
    post("/api/panel/model-policy/sync-worker").done(),
    get("/api/panel/models").done(),
    get("/api/panel/persona/preview-vars").done(),
    get("/api/panel/routing").done(),
    put("/api/panel/routing").done(),
];
