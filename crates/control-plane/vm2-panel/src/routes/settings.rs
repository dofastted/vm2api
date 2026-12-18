//! Route table: 设置 (10 endpoints, inventory/panel-api.json, plus the 10 `/specs` computer-spec
//! routes that exist only in the Rust control plane: `handlers/computer_specs.rs`).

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
    get("/api/panel/computer-specs").done(),
    post("/api/panel/computer-specs").done(),
    put("/api/panel/computer-specs/:id").done(),
    delete("/api/panel/computer-specs/:id").done(),
    get("/api/panel/computer-databases").done(),
    post("/api/panel/computer-databases").done(),
    post("/api/panel/computer-databases/validate").done(),
    post("/api/panel/computer-databases/clear").done(),
    delete("/api/panel/computer-databases/:id").done(),
    get("/api/panel/computer-databases/template").done(),
];
