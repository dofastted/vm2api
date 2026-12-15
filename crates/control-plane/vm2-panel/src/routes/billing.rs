//! Route table: 计费用量 (9 endpoints, inventory/panel-api.json).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/billing").done(),
    get("/api/panel/dashboard").done(),
    get("/api/panel/pricing").done(),
    put("/api/panel/pricing/overrides").done(),
    post("/api/panel/pricing/reprice").done(),
    post("/api/panel/pricing/sync").done(),
    get("/api/panel/statistics").done(),
    get("/api/panel/statistics/leaderboard").done(),
    get("/api/panel/usage").done(),
];
