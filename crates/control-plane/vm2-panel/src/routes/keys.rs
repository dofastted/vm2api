//! Route table: 密钥（API Key + 集成 token） (14 endpoints, inventory/panel-api.json).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/api-keys").done(),
    post("/api/panel/api-keys").done(),
    post("/api/panel/api-keys/scope-preview").done(),
    patch("/api/panel/api-keys/:id").done(),
    delete("/api/panel/api-keys/:id").done(),
    post("/api/panel/api-keys/:id/reset-quota").done(),
    post("/api/panel/api-keys/:id/reveal").done(),
    post("/api/panel/api-keys/:id/rotate").done(),
    get("/api/panel/api-keys/:id/stats").done(),
    get("/api/panel/api-endpoints").done(),
    post("/api/panel/api-endpoints").done(),
    post("/api/panel/api-endpoints/fetch-models").done(),
    patch("/api/panel/api-endpoints/:id").done(),
    delete("/api/panel/api-endpoints/:id").done(),
    post("/api/panel/api-endpoints/:id/fetch-models").done(),
    post("/api/panel/api-endpoints/:id/keys").done(),
    delete("/api/panel/api-endpoints/:id/keys/:keyId").done(),
    patch("/api/panel/api-endpoints/:id/keys/:keyId").done(),
    post("/api/panel/api/messages").done(),
    post("/api/panel/anthropic/messages").done(),
    get("/api/panel/integration/config").done(),
    put("/api/panel/integration/config").done(),
    get("/api/panel/integration/tokens").done(),
    post("/api/panel/integration/tokens").done(),
    patch("/api/panel/integration/tokens/:id").done(),
    delete("/api/panel/integration/tokens/:id").done(),
];
