use crate::{
    gemini_viewer::GeminiViewerState, pool_share::PoolShareState,
    slot_lifecycle_routes::SlotLifecycleBundle,
};
use std::sync::Arc;
use vm2_panel::store::SettingsStore;

pub struct Context {
    pub settings: Arc<dyn SettingsStore>,
    pub gemini_viewer: GeminiViewerState,
    pub pool_share: PoolShareState,
    pub gemini_panel_envs: Option<Arc<dyn GeminiPanelEnvsLoader>>,
    pub slot_lifecycle: Option<Arc<SlotLifecycleBundle>>,
}

#[async_trait::async_trait]
pub trait GeminiPanelEnvsLoader: Send + Sync {
    async fn load_environments(&self) -> Vec<serde_json::Value>;
}

#[derive(Clone)]
pub struct PanelState {
    pub core: vm2_panel::PanelState,
    pub plugin: Arc<Context>,
}
impl std::ops::Deref for PanelState {
    type Target = vm2_panel::PanelState;
    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

/// Both states are instance-local. Only plugin routes receive the extra layer.
pub struct State<T>(pub T);
impl axum::extract::FromRequestParts<vm2_panel::PanelState> for State<PanelState> {
    type Rejection = http::StatusCode;
    async fn from_request_parts(
        parts: &mut http::request::Parts,
        core: &vm2_panel::PanelState,
    ) -> Result<Self, Self::Rejection> {
        let plugin = parts
            .extensions
            .get::<Arc<Context>>()
            .cloned()
            .ok_or(http::StatusCode::SERVICE_UNAVAILABLE)?;
        Ok(Self(PanelState {
            core: core.clone(),
            plugin,
        }))
    }
}

impl Context {
    pub fn new(
        settings: Arc<dyn SettingsStore>,
        slot_lifecycle: Option<Arc<SlotLifecycleBundle>>,
    ) -> Self {
        Self {
            settings,
            slot_lifecycle,
            gemini_viewer: GeminiViewerState::new(),
            pool_share: PoolShareState::new(),
            gemini_panel_envs: None,
        }
    }
}
impl PanelState {
    pub fn new(
        core: vm2_panel::PanelState,
        settings: Arc<dyn SettingsStore>,
        bundle: Option<Arc<SlotLifecycleBundle>>,
    ) -> Self {
        Self {
            core,
            plugin: Arc::new(Context::new(settings, bundle)),
        }
    }
}
