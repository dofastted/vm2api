//! Route table: 插件 (4 endpoints).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/plugins").done(),
    get("/api/panel/plugins/:id").done(),
    put("/api/panel/plugins/:id").done(),
    post("/api/panel/plugins/:id/run").done(),
    post("/api/panel/plugins/:id/recover").done(),
];
