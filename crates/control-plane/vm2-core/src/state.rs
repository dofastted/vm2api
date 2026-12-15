//! `AppState`: the one shared handle every handler and job gets (replaces Node's module-level lets and
//! the dozens of `get x()` closures, runtime.md §5-1). vm2-core cannot name the services of crates
//! above it (store, slot, review …), so those are registered as typed extensions by vm2d at boot and
//! looked up with [`AppState::ext`]; the set is frozen once the state is built.

use crate::commit::{NoopInvalidation, SharedSink};
use crate::config::CoreConfig;
use crate::env::EnvMap;
use crate::role::{Role, RoleCell};
use crate::snapshot::{RoutingSnapshot, Snapshots};
use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Default)]
pub struct Extensions {
    map: HashMap<TypeId, Arc<dyn Any + Send + Sync>>,
}

impl Extensions {
    pub fn insert<T: Send + Sync + 'static>(&mut self, value: Arc<T>) {
        self.map.insert(TypeId::of::<T>(), value);
    }
    pub fn get<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        self.map
            .get(&TypeId::of::<T>())
            .cloned()
            .and_then(|a| a.downcast::<T>().ok())
    }
    pub fn len(&self) -> usize {
        self.map.len()
    }
    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }
}

pub struct AppState {
    pub env: Arc<EnvMap>,
    pub config: Arc<CoreConfig>,
    pub snapshots: Snapshots,
    pub role: RoleCell,
    pub invalidations: SharedSink,
    ext: Extensions,
}

impl AppState {
    pub fn builder(env: EnvMap, config: CoreConfig, routing: RoutingSnapshot) -> AppStateBuilder {
        let initial = if config.standby {
            Role::Standby
        } else {
            Role::Leader
        };
        AppStateBuilder {
            env,
            config,
            routing,
            initial_role: initial,
            invalidations: Arc::new(NoopInvalidation),
            ext: Extensions::default(),
        }
    }

    /// A service registered by vm2d at boot.
    pub fn ext<T: Send + Sync + 'static>(&self) -> Option<Arc<T>> {
        self.ext.get::<T>()
    }

    /// The current normalized routing.json.
    pub fn routing(&self) -> Arc<crate::snapshot::Versioned<RoutingSnapshot>> {
        self.snapshots.routing.load()
    }
}

pub struct AppStateBuilder {
    env: EnvMap,
    config: CoreConfig,
    routing: RoutingSnapshot,
    initial_role: Role,
    invalidations: SharedSink,
    ext: Extensions,
}

impl AppStateBuilder {
    pub fn role(mut self, role: Role) -> Self {
        self.initial_role = role;
        self
    }
    pub fn invalidations(mut self, sink: SharedSink) -> Self {
        self.invalidations = sink;
        self
    }
    pub fn extension<T: Send + Sync + 'static>(mut self, value: Arc<T>) -> Self {
        self.ext.insert(value);
        self
    }
    pub fn build(self) -> Arc<AppState> {
        Arc::new(AppState {
            env: Arc::new(self.env),
            config: Arc::new(self.config),
            snapshots: Snapshots::new(self.routing),
            role: RoleCell::new(self.initial_role),
            invalidations: self.invalidations,
            ext: self.ext,
        })
    }
}
