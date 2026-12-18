//! Route table: 用户/租户 (8 endpoints, inventory/panel-api.json).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/onboarding").done(),
    put("/api/panel/onboarding").done(),
    get("/api/panel/users").done(),
    post("/api/panel/users").done(),
    patch("/api/panel/users/:id").done(),
    delete("/api/panel/users/:id").done(),
    delete("/api/panel/users/:id/2fa").done(),
    get("/api/panel/users/vms").done(),
];
