//! Route table: 密钥（API Key + 集成 token） (14 endpoints, inventory/panel-api.json).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/api-keys").done(),
    post("/api/panel/api-keys").done(),
    patch("/api/panel/api-keys/:id").done(),
    delete("/api/panel/api-keys/:id").done(),
    post("/api/panel/api-keys/:id/reset-quota").done(),
    post("/api/panel/api-keys/:id/reveal").done(),
    post("/api/panel/api-keys/:id/rotate").done(),
    get("/api/panel/api-keys/:id/stats").done(),
    // FIX1 (P9b-01): only the list, answered empty (API direct removed, plan §6.1).
    get("/api/panel/api-endpoints").done(),
    get("/api/panel/integration/config").done(),
    put("/api/panel/integration/config").done(),
    get("/api/panel/integration/tokens").done(),
    post("/api/panel/integration/tokens").done(),
    patch("/api/panel/integration/tokens/:id").done(),
    delete("/api/panel/integration/tokens/:id").done(),
];
