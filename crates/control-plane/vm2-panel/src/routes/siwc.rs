use super::spec::*;

pub const ROUTES: &[RouteSpec] = &[
    get("/api/panel/siwc/terms").done(),
    post("/api/panel/siwc/terms/accept").done(),
];
