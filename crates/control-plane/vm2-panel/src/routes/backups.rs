//! Route table: 备份 (7 endpoints, inventory/panel-api.json).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/backups").done(),
    post("/api/panel/backups").done(),
    delete("/api/panel/backups/:id").done(),
    get("/api/panel/backups/:id/download").download().done(),
    post("/api/panel/backups/:id/restore").done(),
    get("/api/panel/backups/config").done(),
    put("/api/panel/backups/config").done(),
];
