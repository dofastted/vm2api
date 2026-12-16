//! Route table: 通知 (7 endpoints, inventory/panel-api.json).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/notify").done(),
    post("/api/panel/notify/check").done(),
    get("/api/panel/notify/deliveries").done(),
    get("/api/panel/notify/efficiency").done(),
    post("/api/panel/notify/preview").done(),
    post("/api/panel/notify/send-report").done(),
    post("/api/panel/notify/test").done(),
];
