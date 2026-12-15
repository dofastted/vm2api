//! Declarative route table entries.
//!
//! Every `/api/panel/*` and `/admin/*` endpoint that the Rust panel keeps (inventory/panel-api.json,
//! `scope: keep`, 388 entries) is listed once in its group module as `get("/path/:id")` & co.
//! `tools/frontend_coverage.mjs` parses these `get("...").flag(),` entries.
//!
//! Flags document cross-cutting behavior the handler must honor:
//! * `.done()`        — a Rust handler is registered (otherwise the endpoint answers 501);
//! * `.sse()` / `.ws()` / `.download()` — streaming kind (`panel-api.json` `streaming`);
//! * `.same_origin()` — the Node handler consults `sameOriginPost` (crag-shop.mjs:194);
//! * `.public()`      — reachable without a panel session (login, logout, device checkout, ...).

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Method {
    Get,
    Post,
    Put,
    Patch,
    Delete,
}

impl Method {
    pub const fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
            Method::Patch => "PATCH",
            Method::Delete => "DELETE",
        }
    }

    pub fn filter(self) -> axum::routing::MethodFilter {
        use axum::routing::MethodFilter;
        match self {
            Method::Get => MethodFilter::GET,
            Method::Post => MethodFilter::POST,
            Method::Put => MethodFilter::PUT,
            Method::Patch => MethodFilter::PATCH,
            Method::Delete => MethodFilter::DELETE,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Streaming {
    None,
    Sse,
    WebSocket,
    Download,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RouteSpec {
    pub method: Method,
    /// Path pattern with `:param` segments (inventory notation).
    pub path: &'static str,
    pub streaming: Streaming,
    pub same_origin: bool,
    pub public: bool,
    pub implemented: bool,
}

const fn spec(method: Method, path: &'static str) -> RouteSpec {
    RouteSpec {
        method,
        path,
        streaming: Streaming::None,
        same_origin: false,
        public: false,
        implemented: false,
    }
}

pub const fn get(path: &'static str) -> RouteSpec {
    spec(Method::Get, path)
}
pub const fn post(path: &'static str) -> RouteSpec {
    spec(Method::Post, path)
}
pub const fn put(path: &'static str) -> RouteSpec {
    spec(Method::Put, path)
}
pub const fn patch(path: &'static str) -> RouteSpec {
    spec(Method::Patch, path)
}
pub const fn delete(path: &'static str) -> RouteSpec {
    spec(Method::Delete, path)
}

impl RouteSpec {
    pub const fn sse(mut self) -> Self {
        self.streaming = Streaming::Sse;
        self
    }
    pub const fn ws(mut self) -> Self {
        self.streaming = Streaming::WebSocket;
        self
    }
    pub const fn download(mut self) -> Self {
        self.streaming = Streaming::Download;
        self
    }
    pub const fn same_origin(mut self) -> Self {
        self.same_origin = true;
        self
    }
    pub const fn public(mut self) -> Self {
        self.public = true;
        self
    }
    pub const fn done(mut self) -> Self {
        self.implemented = true;
        self
    }

    /// `/api/panel/vms/:id` -> `/api/panel/vms/{id}` (axum 0.8 syntax).
    pub fn axum_path(&self) -> String {
        self.path
            .split('/')
            .map(|seg| match seg.strip_prefix(':') {
                Some(name) => format!("{{{name}}}"),
                None => seg.to_owned(),
            })
            .collect::<Vec<_>>()
            .join("/")
    }

    /// A concrete path for tests (`:id` -> `vm-1`, `:keyId` -> `k-2`, ...).
    pub fn sample_path(&self) -> String {
        self.path
            .split('/')
            .map(|seg| match seg.strip_prefix(':') {
                Some("id") => "vm-1".to_owned(),
                Some("keyId") => "k-2".to_owned(),
                Some("containerId") => "c-3".to_owned(),
                Some("runId") => "r-4".to_owned(),
                Some(_) => "x".to_owned(),
                None => seg.to_owned(),
            })
            .collect::<Vec<_>>()
            .join("/")
    }
}
