//! Route table: 池 (18 endpoints from inventory/panel-api.json + 2 the inventory missed).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/pool/stream").sse().done(),
    get("/api/panel/pools").done(),
    post("/api/panel/pools").done(),
    post("/api/panel/pools/presets/reset").done(),
    get("/api/panel/pools/:id").done(),
    // Not in panel-api.json; scheduler-pools-routes.mjs:1746 / :1815, called by web/src/features/pools/api.ts.
    patch("/api/panel/pools/:id").done(),
    delete("/api/panel/pools/:id").done(),
    get("/api/panel/pools/:id/keys").done(),
    post("/api/panel/pools/:id/keys").done(),
    delete("/api/panel/pools/:id/keys/:keyId").done(),
    put("/api/panel/pools/:id/members").done(),
    post("/api/panel/pools/:id/reset-machine-sticky").done(),
    get("/api/panel/scheduler/events").sse().done(),
    post("/api/panel/scheduler/explain").done(),
    post("/api/panel/scheduler/nodes/:id/unrest").done(),
    get("/api/panel/scheduler/sticky").done(),
    delete("/api/panel/scheduler/sticky").done(),
    get("/api/panel/vm-pools").done(),
    post("/api/panel/vm-pools").done(),
    patch("/api/panel/vm-pools/:id").done(),
    delete("/api/panel/vm-pools/:id").done(),
];
