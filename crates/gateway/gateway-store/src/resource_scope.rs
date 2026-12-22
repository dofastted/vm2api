use crate::{ApiKeyAuthRecord, PLATFORM_OWNER_SENTINEL};
use scheduler_proto::{
    ApiKeyScope, ConfigSnapshot, MainPoolKind, ModelFamily, NodeType, PoolBindingMode, PoolId,
    ResourceRoute,
};
use std::collections::{HashMap, HashSet};

impl ApiKeyAuthRecord {
    pub fn has_resource_scope(&self) -> bool {
        self.policy_str("access_mode").is_some()
    }

    /// Only explicit, current bindings authorize custom pools. Virtual pools are
    /// internal account selectors and can never be requested by a client.
    pub fn resource_routes(
        &self,
        snapshot: &ConfigSnapshot,
        requested: Option<&str>,
        family: Option<ModelFamily>,
        accounts_only: bool,
    ) -> Vec<ResourceRoute> {
        let all = match self.policy_str("access_mode") {
            Some("all") => true,
            Some("scoped") => false,
            _ => return Vec::new(),
        };
        let requested = requested.map(str::trim).filter(|id| !id.is_empty());
        let priority = self.policy_str("default_pool_id");
        let platforms = self.policy_string_list("platforms");
        let (owner, _) = self.resolve_scheduler_owner_scope(false);
        let nodes: HashMap<_, _> = snapshot
            .nodes
            .iter()
            .filter(|node| {
                node.enabled
                    && Some(
                        node.owner_id
                            .as_deref()
                            .filter(|o| !o.is_empty())
                            .unwrap_or(PLATFORM_OWNER_SENTINEL),
                    ) == owner.as_deref()
            })
            .map(|node| (&node.node_key, node))
            .collect();
        let mut pools: Vec<_> = snapshot
            .pools
            .iter()
            .filter(|pool| {
                pool.enabled
                    && match requested {
                        Some(id) => {
                            !id.starts_with("__virtual_")
                                && pool.id == id
                                && self.allowed_pool_ids.contains(&pool.id)
                        }
                        None => {
                            MainPoolKind::from_pool_id(&pool.id).is_some()
                                || self.allowed_pool_ids.contains(&pool.id)
                        }
                    }
            })
            .collect();
        pools.sort_by_key(|p| (priority != Some(p.id.as_str()), p.sort_order, &p.id));
        let mut passes = Vec::new();
        for pool in pools {
            let preferred = priority == Some(pool.id.as_str());
            let mut accounts = Vec::new();
            let mut channels = Vec::new();
            for member in pool.members.iter().filter(|m| m.enabled) {
                let Some(node) = nodes.get(&member.node_key) else {
                    continue;
                };
                let platform = node.resolved_main_pool();
                let matches_family = match family {
                    Some(ModelFamily::Claude) => platform == Some(MainPoolKind::Anthropic),
                    Some(ModelFamily::Openai) => platform == Some(MainPoolKind::Openai),
                    Some(ModelFamily::Gemini) => platform == Some(MainPoolKind::Google),
                    Some(ModelFamily::Other) | None => true,
                };
                if !matches_family {
                    continue;
                }
                if node.node_type == NodeType::ApiEndpoint {
                    if !accounts_only && !pool.id.starts_with("__virtual_") {
                        channels.push(node.node_key.clone());
                    }
                    continue;
                }
                if pool.id.starts_with("__virtual_")
                    && !platform.is_some_and(|kind| {
                        pool.id == kind.virtual_pool_id()
                            && (all || platforms.iter().any(|p| p == kind.as_str()))
                    })
                {
                    continue;
                }
                accounts.push(node.node_key.clone());
            }
            for (channel, node_keys) in [(false, accounts), (true, channels)] {
                if !node_keys.is_empty() {
                    passes.push((
                        (!preferred, channel),
                        ResourceRoute {
                            pool_id: pool.id.clone(),
                            node_keys,
                            preferred,
                        },
                    ));
                }
            }
        }
        passes.sort_by_key(|(order, _)| *order);
        passes.into_iter().map(|(_, route)| route).collect()
    }

    /// Preserve operation-specific restrictions (e.g. CRAG-only or pinned continuations).
    /// An empty intersection must never become the scheduler's unrestricted empty list.
    pub fn resource_scheduler_scope(
        &self,
        mut routes: Vec<ResourceRoute>,
        mut scope: ApiKeyScope,
    ) -> (PoolId, ApiKeyScope) {
        if !scope.allowed_node_keys.is_empty() {
            for route in &mut routes {
                route
                    .node_keys
                    .retain(|key| scope.allowed_node_keys.contains(key));
            }
            routes.retain(|route| !route.node_keys.is_empty());
        }
        let origin = routes
            .first()
            .map(|r| r.pool_id.clone())
            .unwrap_or_default();
        scope.api_key_id = self.id.clone();
        scope.pool_binding_mode = PoolBindingMode::StrictPool;
        scope.default_pool_id = routes.first().map(|r| r.pool_id.clone());
        scope.allowed_pool_ids = routes.iter().map(|r| r.pool_id.clone()).collect();
        scope.owner_id = self.resolve_scheduler_owner_scope(false).0;
        scope.strict_tenant_only = true;
        let mut seen = HashSet::new();
        scope.allowed_node_keys = routes
            .iter()
            .flat_map(|r| &r.node_keys)
            .filter(|k| seen.insert(*k))
            .cloned()
            .collect();
        if scope.allowed_node_keys.is_empty() {
            scope
                .allowed_node_keys
                .push(crate::NO_ELIGIBLE_NODE_SENTINEL.into());
        }
        scope.resource_routes = routes;
        (origin, scope)
    }
}
