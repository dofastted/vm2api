//! Route table: 机器 (plain Docker machines; `:host` = `local` or a node id).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/machines/:host").done(),
    post("/api/panel/machines/:host").done(),
    get("/api/panel/machines/:host/usage").done(),
    delete("/api/panel/machines/:host/jobs/:job").done(),
    get("/api/panel/machines/:host/:id/logs").done(),
    post("/api/panel/machines/:host/:id/start").done(),
    post("/api/panel/machines/:host/:id/stop").done(),
    post("/api/panel/machines/:host/:id/restart").done(),
    post("/api/panel/machines/:host/:id/resize").done(),
    delete("/api/panel/machines/:host/:id").done(),
];
