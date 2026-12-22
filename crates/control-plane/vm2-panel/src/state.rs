//! Shared panel state handed to every handler.

use crate::config::PanelConfig;
use crate::handlers::ws::{NoWsBackend, WsAttach};
use crate::lifecycle::Lifecycle;
use crate::limits::{LoginGuard, RateLimiter};
use crate::origin::CorsPolicy;
use crate::password::db_secret_from_env;
use crate::services::{
    ManagedKeyAuth, MeExtras, MigrationGate, MutationObserver, NoManagedKeys, NoMeExtras,
    NoMigrations, NoResources, NoopMutations, OwnershipResolver,
};
use crate::session::SessionService;
use crate::sse::PanelStreams;
use crate::store::{SessionBackend, SettingsStore, UserStore};
use crate::streams::{
    NoPoolSource, NoVisibleSlots, PoolHubTiming, PoolSeatSource, PoolStreamHub, SchedulerEventHub,
    VisibleSlots,
};
use crate::twofa::TwoFactorService;
use crate::ws::TicketStore;
use crate::ws::console::{
    DesktopConsole, NoDesktopConsole, NoNodeConsole, NoSlotConsole, NodeConsole, SlotConsole,
};
use crate::ws::desktop::SlotDesktop;
use crate::ws::shell::SlotShell;
use std::ops::Deref;
use std::sync::Arc;

/// Clock source (ms since epoch); tests swap it for a fake.
pub type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;

/// Optional loader of enriched Gemini panel environments (`GET /api/panel/gemini` shape),
/// used by `gemini_viewer` and `pool_share`.
#[async_trait::async_trait]
pub trait GeminiPanelEnvsLoader: Send + Sync {
    async fn load_environments(&self) -> Vec<serde_json::Value>;
}

pub struct PanelInner {
    pub extension: Option<Arc<dyn crate::ext::PanelExtension>>,
    pub config: PanelConfig,
    pub cors: CorsPolicy,
    pub settings: Arc<dyn SettingsStore>,
    pub afo_key_meta: Arc<crate::afo_key_meta::AfoKeyMetaStore>,
    pub sessions: SessionService,
    pub two_factor: TwoFactorService,
    pub users: Arc<dyn UserStore>,
    pub gemini_viewer: crate::gemini_viewer::GeminiViewerState,
    pub pool_share: crate::pool_share::PoolShareState,
    pub gemini_panel_envs: Option<Arc<dyn GeminiPanelEnvsLoader>>,
    pub login_guard: LoginGuard,
    pub rate_limiter: RateLimiter,
    pub lifecycle: Lifecycle,
    pub streams: PanelStreams,
    pub tickets: TicketStore,
    pub managed_keys: Arc<dyn ManagedKeyAuth>,
    pub ownership: Arc<dyn OwnershipResolver>,
    pub migrations: Arc<dyn MigrationGate>,
    pub mutations: Arc<dyn MutationObserver>,
    pub me_extras: Arc<dyn MeExtras>,
    /// Database + slot access for the business handlers (P3+).
    pub data: Option<crate::services::PanelData>,
    pub pool_stream: PoolStreamHub,
    /// `None` = scheduler runtime missing (`/scheduler/events` answers 503).
    pub scheduler_events: Option<Arc<SchedulerEventHub>>,
    pub visible_slots: Arc<dyn VisibleSlots>,
    /// Gemini environment terminal (G4).
    pub ws_attach: Arc<dyn WsAttach>,
    /// Slot terminal sessions (`createSlotShell`).
    pub shell: Arc<SlotShell>,
    /// Slot desktop viewers (`createSlotDesktop`).
    pub desktop: Arc<SlotDesktop>,
    /// Cluster node SSH shells.
    pub node_console: Arc<dyn NodeConsole>,
    /// SSE heartbeat period (15 s in Node).
    pub stream_ping_ms: u64,
    pub clock: Clock,
    /// P4 logs / usage / billing / statistics data (`None`: those routes answer 503).
    pub usage: Option<Arc<crate::usage::UsageDeps>>,
    /// Version / changelog / self-update (`None`: those routes answer 503).
    pub release: Option<Arc<crate::handlers::release::ReleaseDeps>>,
    /// P8 CRAG / kernel services (`None`: those routes answer 503 `crag_unconfigured`).
    pub p8: Option<Arc<crate::p8::P8Deps>>,
    /// P5 risk audit / settings / notify / backup (`None`: those routes answer 503).
    pub p5: Option<Arc<crate::p5::P5Deps>>,
    /// P7 proxies / pools / cluster services (`None`: those routes answer 500).
    pub p7: Option<Arc<crate::p7::P7Deps>>,
    /// P10 remaining routes (legacy `/admin/*`, previews, ...; `None`: those routes answer 500).
    pub p10: Option<Arc<crate::p10::P10Deps>>,
    /// P6 slot views and lifecycle (`None`: slot data routes answer 503).
    pub slots: Option<Arc<crate::handlers::slots::SlotsService>>,
    /// Slot lifecycle judge / retirer / reconciler bundle (`/api/panel/lifecycle/*`).
    pub slot_lifecycle:
        Option<Arc<crate::handlers::slots::slot_lifecycle_routes::SlotLifecycleBundle>>,
    /// Built-in panel plugins (`None`: `/api/panel/plugins*` answers 503).
    pub plugins: Option<Arc<dyn crate::handlers::plugins::PluginRuntime>>,
}

/// Cheap-to-clone handle (`axum::extract::State`).
#[derive(Clone)]
pub struct PanelState(pub Arc<PanelInner>);

impl Deref for PanelState {
    type Target = PanelInner;
    fn deref(&self) -> &PanelInner {
        &self.0
    }
}

impl PanelState {
    pub fn now(&self) -> i64 {
        (self.clock)()
    }
}

/// Builder with conservative defaults for every service port.
pub struct PanelStateBuilder {
    extension: Option<Arc<dyn crate::ext::PanelExtension>>,
    config: PanelConfig,
    settings: Arc<dyn SettingsStore>,
    users: Arc<dyn UserStore>,
    sessions: Arc<dyn SessionBackend>,
    managed_keys: Arc<dyn ManagedKeyAuth>,
    ownership: Arc<dyn OwnershipResolver>,
    migrations: Arc<dyn MigrationGate>,
    mutations: Arc<dyn MutationObserver>,
    me_extras: Arc<dyn MeExtras>,
    data: Option<crate::services::PanelData>,
    scheduler_events: Option<Arc<SchedulerEventHub>>,
    visible_slots: Arc<dyn VisibleSlots>,
    ws_attach: Arc<dyn WsAttach>,
    stream_ping_ms: u64,
    pool_source: Arc<dyn PoolSeatSource>,
    pool_timing: PoolHubTiming,
    slot_console: Arc<dyn SlotConsole>,
    desktop_console: Arc<dyn DesktopConsole>,
    node_console: Arc<dyn NodeConsole>,
    ws_heartbeat: Option<std::time::Duration>,
    clock: Clock,
    usage: Option<Arc<crate::usage::UsageDeps>>,
    release: Option<Arc<crate::handlers::release::ReleaseDeps>>,
    p8: Option<Arc<crate::p8::P8Deps>>,
    p5: Option<Arc<crate::p5::P5Deps>>,
    p7: Option<Arc<crate::p7::P7Deps>>,
    p10: Option<Arc<crate::p10::P10Deps>>,
    slots: Option<Arc<crate::handlers::slots::SlotsService>>,
    slot_lifecycle: Option<Arc<crate::handlers::slots::slot_lifecycle_routes::SlotLifecycleBundle>>,
    gemini_panel_envs: Option<Arc<dyn GeminiPanelEnvsLoader>>,
    afo_meta_on_change: Option<crate::afo_key_meta::AfoMetaChangeHook>,
    plugins: Option<Arc<dyn crate::handlers::plugins::PluginRuntime>>,
}

impl PanelStateBuilder {
    pub fn new(
        config: PanelConfig,
        settings: Arc<dyn SettingsStore>,
        users: Arc<dyn UserStore>,
        sessions: Arc<dyn SessionBackend>,
    ) -> Self {
        Self {
            config,
            settings,
            users,
            sessions,
            managed_keys: Arc::new(NoManagedKeys),
            ownership: Arc::new(NoResources),
            migrations: Arc::new(NoMigrations),
            mutations: Arc::new(NoopMutations),
            me_extras: Arc::new(NoMeExtras),
            data: None,
            scheduler_events: None,
            visible_slots: Arc::new(NoVisibleSlots),
            ws_attach: Arc::new(NoWsBackend),
            stream_ping_ms: 15_000,
            pool_source: Arc::new(NoPoolSource),
            pool_timing: PoolHubTiming::default(),
            slot_console: Arc::new(NoSlotConsole),
            desktop_console: Arc::new(NoDesktopConsole),
            node_console: Arc::new(NoNodeConsole),
            ws_heartbeat: None,
            clock: Arc::new(crate::jscompat_local::now_ms),
            usage: None,
            release: None,
            p8: None,
            p5: None,
            p7: None,
            p10: None,
            extension: None,
            slots: None,
            slot_lifecycle: None,
            gemini_panel_envs: None,
            afo_meta_on_change: None,
            plugins: None,
        }
    }

    /// Async post-commit hook awaited after `afo_key_meta` / `afo_key_meta_archive` mutations so
    /// the local gateway runtime view has read-after-write visibility before HTTP responses return.
    pub fn afo_meta_on_change(mut self, hook: crate::afo_key_meta::AfoMetaChangeHook) -> Self {
        self.afo_meta_on_change = Some(hook);
        self
    }

    /// Slot lifecycle bundle (judge / retirer / reconciler) behind `/api/panel/lifecycle/*`.
    pub fn slot_lifecycle(
        mut self,
        v: Arc<crate::handlers::slots::slot_lifecycle_routes::SlotLifecycleBundle>,
    ) -> Self {
        self.slot_lifecycle = Some(v);
        self
    }

    /// Enriched Gemini panel environment loader (used by `/api/panel/gv/*` and `/api/panel/pool-share/*`).
    pub fn gemini_panel_envs(mut self, v: Arc<dyn GeminiPanelEnvsLoader>) -> Self {
        self.gemini_panel_envs = Some(v);
        self
    }

    /// Services behind the P8 CRAG / kernel routes.
    pub fn p8(mut self, v: Arc<crate::p8::P8Deps>) -> Self {
        self.p8 = Some(v);
        self
    }

    /// Risk audit / settings / notify / backup routes (P5).
    pub fn p5(mut self, v: Arc<crate::p5::P5Deps>) -> Self {
        self.p5 = Some(v);
        self
    }

    /// Version / changelog / update routes.
    pub fn release(mut self, v: Arc<crate::handlers::release::ReleaseDeps>) -> Self {
        self.release = Some(v);
        self
    }

    /// Store behind the P4 log / usage / statistics routes.
    pub fn usage(mut self, v: Arc<crate::usage::UsageDeps>) -> Self {
        self.usage = Some(v);
        self
    }

    /// Services behind the P10 routes (legacy `/admin/*`, previews, model policy, pricing, ...).
    pub fn p10(mut self, v: Arc<crate::p10::P10Deps>) -> Self {
        self.p10 = Some(v);
        self
    }

    /// Services behind the P7 proxy / pool / cluster routes.
    pub fn p7(mut self, v: Arc<crate::p7::P7Deps>) -> Self {
        self.p7 = Some(v);
        self
    }

    /// P6 slot services (data source behind `/api/panel/vms*`).
    pub fn slots(mut self, v: Arc<crate::handlers::slots::SlotsService>) -> Self {
        self.slots = Some(v);
        self
    }

    /// Built-in panel plugins runtime (`/api/panel/plugins*`).
    pub fn plugins(mut self, v: Arc<dyn crate::handlers::plugins::PluginRuntime>) -> Self {
        self.plugins = Some(v);
        self
    }

    pub fn scheduler_events(mut self, v: Arc<SchedulerEventHub>) -> Self {
        self.scheduler_events = Some(v);
        self
    }

    pub fn visible_slots(mut self, v: Arc<dyn VisibleSlots>) -> Self {
        self.visible_slots = v;
        self
    }

    pub fn ws_attach(mut self, v: Arc<dyn WsAttach>) -> Self {
        self.ws_attach = v;
        self
    }

    /// Heartbeat of `/scheduler/events` and the pool hub's `: ping` (15 s in Node).
    pub fn stream_ping_ms(mut self, v: u64) -> Self {
        self.stream_ping_ms = v.max(1);
        self.pool_timing.ping = std::time::Duration::from_millis(self.stream_ping_ms);
        self
    }

    /// Seats / proxy data behind `/api/panel/pool/stream`.
    pub fn pool_source(mut self, v: Arc<dyn PoolSeatSource>) -> Self {
        self.pool_source = v;
        self
    }

    pub fn pool_timing(mut self, v: PoolHubTiming) -> Self {
        self.pool_timing = v;
        self
    }

    /// Slot side of the terminal (docker exec TTY / KVM agent).
    pub fn slot_console(mut self, v: Arc<dyn SlotConsole>) -> Self {
        self.slot_console = v;
        self
    }

    pub fn desktop_console(mut self, v: Arc<dyn DesktopConsole>) -> Self {
        self.desktop_console = v;
        self
    }

    pub fn node_console(mut self, v: Arc<dyn NodeConsole>) -> Self {
        self.node_console = v;
        self
    }

    /// Override the WebSocket protocol-ping period (Node: 20 s, login shell 15 s) — tests only.
    pub fn ws_heartbeat(mut self, v: std::time::Duration) -> Self {
        self.ws_heartbeat = Some(v);
        self
    }

    pub fn managed_keys(mut self, v: Arc<dyn ManagedKeyAuth>) -> Self {
        self.managed_keys = v;
        self
    }

    pub fn ownership(mut self, v: Arc<dyn OwnershipResolver>) -> Self {
        self.ownership = v;
        self
    }

    pub fn migrations(mut self, v: Arc<dyn MigrationGate>) -> Self {
        self.migrations = v;
        self
    }

    pub fn mutations(mut self, v: Arc<dyn MutationObserver>) -> Self {
        self.mutations = v;
        self
    }

    pub fn me_extras(mut self, v: Arc<dyn MeExtras>) -> Self {
        self.me_extras = v;
        self
    }

    pub fn data(mut self, v: crate::services::PanelData) -> Self {
        self.data = Some(v);
        self
    }

    pub fn clock(mut self, v: Clock) -> Self {
        self.clock = v;
        self
    }

    pub fn extension(mut self, ext: Arc<dyn crate::ext::PanelExtension>) -> Self {
        self.extension = Some(ext);
        self
    }

    pub fn build(self) -> PanelState {
        let cfg = self.config;
        let db_secret = db_secret_from_env(&cfg.env);
        let prefixes = self
            .extension
            .as_ref()
            .map(|ext| ext.session_token_prefixes())
            .unwrap_or_default();
        PanelState(Arc::new(PanelInner {
            extension: self.extension,
            cors: CorsPolicy::from_env(&cfg.env),
            settings: self.settings.clone(),
            afo_key_meta: Arc::new(crate::afo_key_meta::AfoKeyMetaStore::new(
                self.settings.clone(),
                self.afo_meta_on_change,
            )),
            sessions: SessionService::new_with_settings(
                self.sessions,
                self.users.clone(),
                Some(self.settings.clone()),
                cfg.admin.username.clone(),
            )
            .with_prefixes(prefixes),
            two_factor: TwoFactorService::new(self.settings, db_secret),
            users: self.users,
            gemini_viewer: crate::gemini_viewer::GeminiViewerState::new(),
            pool_share: crate::pool_share::PoolShareState::new(),
            gemini_panel_envs: self.gemini_panel_envs,
            login_guard: LoginGuard::new(),
            rate_limiter: RateLimiter::new(cfg.rate_capacity, cfg.rate_refill_per_sec, None),
            lifecycle: Lifecycle::new(),
            streams: PanelStreams::new(),
            tickets: TicketStore::new(),
            managed_keys: self.managed_keys,
            ownership: self.ownership,
            migrations: self.migrations,
            mutations: self.mutations,
            me_extras: self.me_extras,
            data: self.data,
            pool_stream: PoolStreamHub::new(
                self.pool_source,
                self.visible_slots.clone(),
                self.clock.clone(),
                self.pool_timing,
            ),
            scheduler_events: self.scheduler_events,
            visible_slots: self.visible_slots,
            ws_attach: self.ws_attach,
            shell: Arc::new(SlotShell::new(self.slot_console, self.ws_heartbeat)),
            desktop: Arc::new(SlotDesktop::new(self.desktop_console, self.ws_heartbeat)),
            node_console: self.node_console,
            stream_ping_ms: self.stream_ping_ms,
            clock: self.clock,
            usage: self.usage,
            release: self.release,
            p8: self.p8,
            p5: self.p5,
            p7: self.p7,
            p10: self.p10,
            slots: self.slots,
            slot_lifecycle: self.slot_lifecycle,
            plugins: self.plugins,
            config: cfg,
        }))
    }
}
