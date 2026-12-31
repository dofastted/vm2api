use super::cluster::{ClusterApi, ClusterFailure, ClusterResult, Creator};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::sync::Arc;
use vm2_cluster::ClusterError;
use vm2_cluster::local_status::LocalStatus;
use vm2_cluster::manager::ClusterManager;
use vm2_cluster::node_containers;
use vm2_cluster::node_images::SlotImageJobs;
use vm2_cluster::repo::NodeRecord;

fn from_cluster(e: ClusterError) -> ClusterFailure {
    ClusterFailure::new(e.status, &e.code, e.message)
}

pub trait PreflightFacts: Send + Sync {
    fn image_ref(&self, kernel: &str, runtime: &str) -> Result<String, String>;
    fn slot_memory(&self) -> String;
    fn allow_tcg(&self) -> bool;
    fn memory_pressure(&self, node_id: &str) -> Value;
}

#[async_trait]
pub trait MigrationRunner: Send + Sync {
    async fn slot_exists(&self, vm_id: &str) -> bool;
    async fn job(&self, vm_id: &str) -> Result<Option<Value>, ClusterError>;
    async fn start(
        &self,
        vm_id: &str,
        body: &Value,
        bind_subscription: bool,
    ) -> Result<Value, ClusterError>;
}

pub struct ManagerApi {
    pub mgr: Arc<ClusterManager>,
    /// Shared process-wide job registry; also checked by `assert_node_editable` for running builds.
    pub images: Arc<SlotImageJobs>,
    pub local: Arc<LocalStatus>,
    pub facts: Arc<dyn PreflightFacts>,
    pub migrations: Arc<dyn MigrationRunner>,
    pub creator_columns: bool,
}

impl ManagerApi {
    async fn view(&self, node: &NodeRecord) -> Value {
        let mut v = self.mgr.view(node).await;
        let id = node.id();
        if let Value::Object(o) = &mut v {
            let tail: Vec<(String, Value)> = ["bridge", "install", "direct_link"]
                .iter()
                .filter_map(|k| o.shift_remove(*k).map(|x| ((*k).to_owned(), x)))
                .collect();
            o.insert("memory_pressure".into(), self.facts.memory_pressure(&id));
            for (k, x) in tail {
                o.insert(k, x);
            }
        }
        v
    }

    async fn node(&self, id: &str) -> ClusterResult<NodeRecord> {
        self.mgr
            .repo
            .get(id)
            .await
            .map_err(from_cluster)?
            .ok_or_else(|| ClusterFailure::new(404, "node_not_found", "节点不存在"))
    }

    async fn engine(&self, id: &str) -> ClusterResult<vm2_cluster::node_images::NodeEngine> {
        self.mgr.docker(id).await.map_err(from_cluster)
    }
}

fn engine_err(e: vm2_slot::docker_engine::EngineError) -> ClusterFailure {
    ClusterFailure::new(e.status, e.code, e.message)
}

fn js(v: Option<&vm2_slot::jscompat_local::json::JsValue>) -> Value {
    v.map(vm2_slot::json_bridge::to_serde)
        .unwrap_or(Value::Null)
}

#[async_trait]
impl ClusterApi for ManagerApi {
    async fn list(&self, include_created_by: bool) -> ClusterResult<Vec<Value>> {
        let _ = include_created_by;
        let nodes = self.mgr.repo.list().await.map_err(from_cluster)?;
        let mut out = Vec::with_capacity(nodes.len());
        for n in &nodes {
            out.push(self.view(n).await);
        }
        Ok(out)
    }

    async fn local_status(&self, refresh: bool) -> ClusterResult<Value> {
        self.local.get(refresh).await.map_err(from_cluster)
    }

    async fn add(&self, body: &Value, creator: Option<Creator>) -> ClusterResult<Value> {
        let node = self.mgr.add(body).await.map_err(from_cluster)?;
        let mut v = self.view(&node).await;
        v["created_by"] = match creator {
            Some(c) => json!({ "source": c.source, "user_id": c.user_id, "username": c.username }),
            None => Value::Null,
        };
        Ok(v)
    }

    async fn probe(&self, body: &Value) -> ClusterResult<Value> {
        self.mgr.probe(body).await.map_err(from_cluster)
    }

    async fn get(&self, id: &str) -> ClusterResult<Value> {
        let node = self.node(id).await?;
        Ok(self.view(&node).await)
    }

    async fn update(&self, id: &str, body: &Value) -> ClusterResult<Value> {
        let saved = self.mgr.update(id, body).await.map_err(from_cluster)?;
        Ok(self.view(&saved).await)
    }

    async fn probe_update(&self, id: &str, body: &Value) -> ClusterResult<Value> {
        self.mgr.probe_update(id, body).await.map_err(from_cluster)
    }

    async fn remove(&self, id: &str) -> ClusterResult<()> {
        self.mgr.remove(id).await.map_err(from_cluster)
    }

    async fn reconnect(&self, id: &str) -> ClusterResult<Value> {
        self.mgr.reconnect(id).map_err(from_cluster)?;
        self.get(id).await
    }

    async fn set_direct_link(&self, id: &str, body: &Value) -> ClusterResult<Value> {
        self.mgr
            .set_direct_link(id, body)
            .await
            .map_err(from_cluster)?;
        self.get(id).await
    }

    async fn clear_direct_link(&self, id: &str) -> ClusterResult<Value> {
        self.mgr.clear_direct_link(id).await.map_err(from_cluster)?;
        self.get(id).await
    }

    async fn docker_info(&self, id: &str) -> ClusterResult<Value> {
        let engine = self.engine(id).await?;
        node_containers::docker_info(&engine)
            .await
            .map_err(from_cluster)
    }

    async fn preflight(&self, id: &str, kernel: &str, runtime: &str) -> ClusterResult<Value> {
        self.node(id).await?;
        let memory = self.facts.slot_memory();
        let input = vm2_cluster::preflight::PreflightInput {
            runtime_kvm: runtime == "kvm",
            image_ref: self.facts.image_ref(kernel, runtime),
            slot_memory: &memory,
            allow_tcg: self.facts.allow_tcg(),
            arches: vm2_cluster::preflight::AMD64,
        };
        Ok(vm2_cluster::preflight::preflight_node(&self.mgr, id, &input).await)
    }

    async fn start_slot_image(
        &self,
        id: &str,
        kernel: &str,
        runtime: &str,
    ) -> ClusterResult<Value> {
        let job = self
            .images
            .start(id, kernel, runtime)
            .map_err(from_cluster)?;
        Ok(job.view().to_json())
    }

    async fn slot_image_job(
        &self,
        id: &str,
        kernel: &str,
        runtime: Option<&str>,
    ) -> ClusterResult<Value> {
        Ok(self
            .images
            .job(id, kernel, runtime)
            .map_or(Value::Null, |j| j.to_json()))
    }

    async fn start_docker_install(&self, id: &str) -> ClusterResult<Value> {
        let job = self
            .mgr
            .start_docker_install(id)
            .await
            .map_err(from_cluster)?;
        Ok(json!({
            "status": job.status, "log": job.log, "exit_code": job.exit_code,
            "started_at": vm2_slot::util::iso_from_ms(job.started_at_ms),
            "finished_at": job.finished_at_ms.map(vm2_slot::util::iso_from_ms),
        }))
    }

    async fn list_containers(&self, id: &str) -> ClusterResult<Vec<Value>> {
        let engine = self.engine(id).await?;
        let rows = engine.list_containers().await.map_err(engine_err)?;
        Ok(rows.iter().map(container_view).collect())
    }

    async fn create_container(&self, id: &str, body: &Value) -> ClusterResult<Value> {
        let engine = self.engine(id).await?;
        node_containers::create_and_start_container(&engine, body)
            .await
            .map_err(from_cluster)
    }

    async fn remove_container(&self, id: &str, cid: &str) -> ClusterResult<()> {
        let engine = self.engine(id).await?;
        node_containers::remove_container(&engine, cid)
            .await
            .map_err(from_cluster)
    }

    async fn container_logs(
        &self,
        id: &str,
        cid: &str,
        tail: i64,
        tty: Option<bool>,
    ) -> ClusterResult<Value> {
        let engine = self.engine(id).await?;
        node_containers::container_logs(&engine, cid, tail, tty)
            .await
            .map_err(from_cluster)
    }

    async fn container_action(&self, id: &str, cid: &str, action: &str) -> ClusterResult<()> {
        let engine = self.engine(id).await?;
        node_containers::container_action(&engine, cid, action)
            .await
            .map_err(from_cluster)
    }

    async fn slot_exists(&self, vm_id: &str) -> bool {
        self.migrations.slot_exists(vm_id).await
    }

    async fn migration_job(&self, vm_id: &str) -> ClusterResult<Value> {
        Ok(self
            .migrations
            .job(vm_id)
            .await
            .map_err(from_cluster)?
            .unwrap_or(Value::Null))
    }

    async fn start_migration(
        &self,
        vm_id: &str,
        body: &Value,
        bind_subscription: bool,
    ) -> ClusterResult<Value> {
        self.migrations
            .start(vm_id, body, bind_subscription)
            .await
            .map_err(from_cluster)
    }
}

pub fn container_view(c: &vm2_slot::jscompat_local::json::JsValue) -> Value {
    let s = |k: &str| c.get(k).map(|v| js(Some(v))).unwrap_or(Value::Null);
    let name = c
        .get("Names")
        .and_then(|n| n.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let name = name.strip_prefix('/').unwrap_or(name);
    let created = c
        .get("Created")
        .and_then(|v| v.as_f64())
        .filter(|n| *n != 0.0)
        .map(|n| json!(vm2_slot::util::iso_from_ms((n * 1000.0) as i64)))
        .unwrap_or(Value::Null);
    let mut ports: Vec<String> = Vec::new();
    for p in c
        .get("Ports")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
    {
        let public = p.get("PublicPort").filter(|v| v.truthy());
        let Some(public) = public else { continue };
        let ip = p.get("IP").and_then(|v| v.as_str()).unwrap_or("");
        let prefix = if !ip.is_empty() && ip != "0.0.0.0" && ip != "::" {
            format!("{ip}:")
        } else {
            String::new()
        };
        let private = p
            .get("PrivatePort")
            .map(|v| v.to_js_string())
            .unwrap_or_default();
        let kind = p.get("Type").map(|v| v.to_js_string()).unwrap_or_default();
        let entry = format!("{prefix}{}:{private}/{kind}", public.to_js_string());
        if !ports.contains(&entry) {
            ports.push(entry);
        }
    }
    let label = |k: &str| {
        c.get("Labels")
            .and_then(|l| l.get(k))
            .and_then(|v| v.as_str())
            .map(str::to_owned)
    };
    let vm_id = label("kin.vm.id")
        .filter(|s| !s.is_empty())
        .or_else(|| label("kin.egress.vm").filter(|s| !s.is_empty()));
    let role = if label("kin.vm.id").is_some_and(|s| !s.is_empty()) {
        json!("slot")
    } else if label("kin.egress").as_deref() == Some("1") {
        json!("egress")
    } else {
        Value::Null
    };
    json!({
        "id": s("Id"),
        "name": name,
        "image": s("Image"),
        "state": s("State"),
        "status": s("Status"),
        "created_at": created,
        "ports": ports,
        "managed": label("vm2api.cluster").as_deref() == Some("1"),
        "vm_id": vm_id,
        "role": role,
    })
}

pub struct VmStoreMigrations {
    pub store: Arc<vm2_slot::vm_file::VmStore>,
    pub registry: Arc<vm2_cluster::migration::Migrations>,
    pub ops: Arc<dyn vm2_cluster::migration::MigrationOps>,
    pub routing: Arc<dyn Fn() -> Value + Send + Sync>,
    pub watchdog: Option<Arc<dyn vm2_cluster::migration::MigrationWatchdog>>,
    pub scheduler: Option<Arc<dyn vm2_cluster::migration::DrainSource>>,
    pub spawn: Arc<dyn Fn(String, vm2_cluster::migration::BoxFut<'static, ()>) + Send + Sync>,
    pub new_job_id: Arc<dyn Fn() -> String + Send + Sync>,
}

#[async_trait]
impl MigrationRunner for VmStoreMigrations {
    async fn slot_exists(&self, vm_id: &str) -> bool {
        self.store.read(vm_id).ok().flatten().is_some()
    }

    async fn job(&self, vm_id: &str) -> Result<Option<Value>, ClusterError> {
        Ok(self
            .registry
            .job_view(&self.store, vm_id)
            .map(|o| Value::Object(vm2_slot::json_bridge::obj_to_serde(&o))))
    }

    async fn start(
        &self,
        vm_id: &str,
        body: &Value,
        bind_subscription: bool,
    ) -> Result<Value, ClusterError> {
        let args = vm2_cluster::migration::MigrationArgs {
            store: self.store.clone(),
            id: vm_id.to_owned(),
            body: vm2_slot::json_bridge::from_serde(body),
            routing: vm2_slot::json_bridge::from_serde(&(self.routing)()),
            ops: self.ops.clone(),
            watchdog: self.watchdog.clone(),
            scheduler: self.scheduler.clone(),
            bind_subscription,
            job_id: (self.new_job_id)(),
        };
        let (job, run) = vm2_cluster::migration::start_slot_migration(&self.registry, args)?;
        (self.spawn)(vm_id.to_owned(), run);
        Ok(Value::Object(vm2_slot::json_bridge::obj_to_serde(&job)))
    }
}
