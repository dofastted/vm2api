//! Route table: 其他（版本/更新/数据库/cpu-profile + 17 个 /admin 旧接口） (22 endpoints, inventory/panel-api.json,
//! + `GET /admin/vms/:id`, a Node route the inventory missed).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/admin/intercept/rules").done(),
    put("/admin/intercept/rules").done(),
    delete("/admin/intercept/rules").done(),
    post("/admin/models/refresh").done(),
    get("/admin/quota").done(),
    get("/admin/routing").done(),
    post("/admin/routing").done(),
    put("/admin/routing").done(),
    get("/admin/usage/summary").done(),
    post("/admin/vm/claude-code/update").done(),
    get("/admin/vm/claude-code/version").done(),
    get("/admin/vm/oauth").done(),
    post("/admin/vm/oauth/refresh").done(),
    get("/admin/vms").done(),
    // Not in panel-api.json; panel-routes.mjs:2820 (`GET /admin/vms/<id>`), P10.
    get("/admin/vms/:id").done(),
    post("/admin/vms/:id/activate").done(),
    post("/admin/vms/:id/deactivate").done(),
    post("/admin/vms/:id/probe").done(),
    post("/admin/vms/probe-all").done(),
    get("/api/panel/changelog").done(),
    get("/api/panel/database/metrics").done(),
    // Node-only inspector sampler: answered 410 (DIFFERENCES P10-01).
    post("/api/panel/debug/cpu-profile").done(),
    post("/api/panel/update").done(),
    get("/api/panel/version").done(),
    post("/api/panel/remediation/recover").done(),
    get("/api/panel/analytics/pool-mortality").done(),
];
