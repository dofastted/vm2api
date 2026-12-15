//! Route table: 登录与二次验证 (9 endpoints, inventory/panel-api.json).

use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/2fa").done(),
    post("/api/panel/2fa/disable").done(),
    post("/api/panel/2fa/enable").done(),
    post("/api/panel/2fa/recovery").done(),
    post("/api/panel/2fa/setup").done(),
    post("/api/panel/login").public().done(),
    post("/api/panel/login/totp").public().done(),
    post("/api/panel/logout").public().done(),
    get("/api/panel/me").done(),
];
