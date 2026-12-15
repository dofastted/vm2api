//! Route table: 集群 (28 endpoints, inventory/panel-api.json).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/cluster/local").done(),
    get("/api/panel/cluster/nodes").done(),
    post("/api/panel/cluster/nodes").done(),
    get("/api/panel/cluster/nodes/:id").done(),
    patch("/api/panel/cluster/nodes/:id").done(),
    delete("/api/panel/cluster/nodes/:id").done(),
    put("/api/panel/cluster/nodes/:id/direct-link").done(),
    delete("/api/panel/cluster/nodes/:id/direct-link").done(),
    get("/api/panel/cluster/nodes/:id/docker/containers").done(),
    post("/api/panel/cluster/nodes/:id/docker/containers").done(),
    delete("/api/panel/cluster/nodes/:id/docker/containers/:containerId").done(),
    get("/api/panel/cluster/nodes/:id/docker/containers/:containerId/logs").done(),
    post("/api/panel/cluster/nodes/:id/docker/containers/:containerId/restart").done(),
    post("/api/panel/cluster/nodes/:id/docker/containers/:containerId/start").done(),
    post("/api/panel/cluster/nodes/:id/docker/containers/:containerId/stop").done(),
    get("/api/panel/cluster/nodes/:id/docker/info").done(),
    get("/api/panel/cluster/nodes/:id/docker/install").done(),
    post("/api/panel/cluster/nodes/:id/docker/install").done(),
    post("/api/panel/cluster/nodes/:id/preflight").done(),
    post("/api/panel/cluster/nodes/:id/probe").done(),
    post("/api/panel/cluster/nodes/:id/reconnect").done(),
    get("/api/panel/cluster/nodes/:id/shell")
        .ws()
        .public()
        .done(),
    post("/api/panel/cluster/nodes/:id/shell-ticket").done(),
    get("/api/panel/cluster/nodes/:id/slot-image").done(),
    post("/api/panel/cluster/nodes/:id/slot-image").done(),
    post("/api/panel/cluster/nodes/probe").done(),
    get("/api/panel/vms/:id/migration").done(),
    post("/api/panel/vms/:id/migration").same_origin().done(),
];
