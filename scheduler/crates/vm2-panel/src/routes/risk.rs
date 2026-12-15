//! Route table: 风控审计 (20 endpoints, inventory/panel-api.json, + `GET /jev-intercept/health`,
//! the per judge key health data route the user approved 12-10; no Node counterpart).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/distill").done(),
    put("/api/panel/distill").done(),
    get("/api/panel/evidence").done(),
    get("/api/panel/evidence/:id").done(),
    post("/api/panel/evidence/:id/pin").done(),
    post("/api/panel/evidence/unpin").done(),
    get("/api/panel/jev-intercept").done(),
    put("/api/panel/jev-intercept").done(),
    get("/api/panel/jev-intercept/health").done(),
    post("/api/panel/jev-intercept/models").done(),
    post("/api/panel/jev-intercept/probe").done(),
    post("/api/panel/jev-intercept/quota").done(),
    post("/api/panel/jev-intercept/resume").done(),
    get("/api/panel/jev-usage").done(),
    delete("/api/panel/policy-device-cooldowns").done(),
    get("/api/panel/policy-devices/:id").done(),
    get("/api/panel/protocol-entry").done(),
    get("/api/panel/protocol-entry/events").done(),
    delete("/api/panel/refusal-device-blocks").done(),
    get("/api/panel/refusal-guards").done(),
    put("/api/panel/refusal-guards").done(),
    delete("/api/panel/refusal-guards").done(),
    delete("/api/panel/refusal-guards/:id").done(),
    delete("/api/panel/refusal-session-blocks").done(),
];
