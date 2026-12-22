//! Direct-link gateway deploy on a node (`cluster/direct-link.mjs:200-304`): the
//! `kin-slot-gate` container that terminates KSG1 streams next to the slots.
//!
//! [`ensure_node_gate`] (re)creates it when the spec digest changed (binary + config pushed
//! over SFTP, container recreated from the newest slot image on the node) and reads back the
//! certificate the gate generated, for pinning; [`remove_node_gate`] tears it down. Without a
//! direct link nothing is deployed and slot traffic stays on the SSH path (S10 relays).
//!
//! Command sequences, file bytes and Engine requests are Node's (golden `gate.json`).

use std::time::Duration;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use vm2_slot::docker_engine::{Engine, EngineError, docker_message};

use crate::direct::{GateLink, cert_sha256_of_der, pem_to_der};
use crate::docker_ssh::SshDockerConnector;
use crate::error::{ClusterError, ClusterResult};
use crate::js::{to_js, to_serde};
use crate::node_host::NodeHost;
use crate::remote_fs::{NameRng, read_remote_file_no_follow, run_remote, write_body};
use crate::ssh::session::{SshSession, shell_quote};

pub const GATE_CONTAINER: &str = "kin-slot-gate";
pub const GATE_MOUNT: &str = "/etc/kin-slot-gate";
pub const SLOT_IMAGE_PREFIX: &str = "vm2api/kin-slot-";
pub const CERT_WAIT_TRIES: u32 = 20;
pub const CERT_WAIT_MS: u64 = 250;

/// `gateConfigBody({ host, link })`: `JSON.stringify({...}, null, 2) + '\n'`.
pub fn gate_config_body(host: &NodeHost, link: &GateLink) -> String {
    let doc = json!({
        "listen": format!("0.0.0.0:{}", link.port),
        "root": host.root,
        "token": link.token,
        "tls_dir": format!("{GATE_MOUNT}/tls"),
    });
    format!(
        "{}\n",
        serde_json::to_string_pretty(&doc).unwrap_or_default()
    )
}

/// `gateContainer({ host, imageRef, body, binaryDigest })` → `(digest, spec)`.
pub fn gate_container(
    host: &NodeHost,
    image_ref: &str,
    body: &str,
    binary_digest: &str,
) -> (String, Value) {
    let user = format!("{}:{}", host.uid, host.gid);
    let mut h = Sha256::new();
    h.update(body.as_bytes());
    h.update(image_ref.as_bytes());
    h.update(user.as_bytes());
    h.update(binary_digest.as_bytes());
    let digest = hex::encode(h.finalize())[..16].to_string();
    let vms = format!("{}/vms", host.root);
    let cap_add: Vec<&str> = if host.uid == 0 {
        vec!["DAC_OVERRIDE"]
    } else {
        Vec::new()
    };
    let spec = json!({
        "Image": image_ref,
        "User": user,
        "Entrypoint": [format!("{GATE_MOUNT}/kin-slot-gate")],
        "Cmd": ["-config", format!("{GATE_MOUNT}/gate.json")],
        "Labels": { "kin.gate": "1", "kin.gate.cfg": digest, "vm2api.cluster": "1" },
        "HostConfig": {
            "NetworkMode": "host",
            "Binds": [
                format!("{}/gate:{GATE_MOUNT}:ro", host.root),
                format!("{}/gate/tls:{GATE_MOUNT}/tls", host.root),
                format!("{vms}:{vms}:ro"),
            ],
            "RestartPolicy": { "Name": "unless-stopped" },
            "ReadonlyRootfs": true,
            "CapDrop": ["ALL"],
            "CapAdd": cap_add,
            "SecurityOpt": ["no-new-privileges"],
        },
    });
    (digest, spec)
}

fn engine_err(e: EngineError) -> ClusterError {
    ClusterError::new(e.status, e.code, e.message)
}

/// `dockerJson`'s refusal: 404 / 409 keep their status, anything else is 502.
pub fn docker_json_error(status: u16, message: &str) -> ClusterError {
    let st = if status == 404 || status == 409 {
        status
    } else {
        502
    };
    ClusterError::new(st, "docker_api_error", message)
}

/// `openSftp(client)`.
pub async fn open_sftp(
    s: &dyn SshSession,
) -> ClusterResult<std::sync::Arc<dyn crate::ssh::sftp::Sftp>> {
    s.sftp().await.map_err(|e| {
        ClusterError::new(502, "sftp_failed", format!("打开 SFTP 失败：{}", e.message))
    })
}

/// `dockerJson(docker, { path: '/images/json', timeoutMs })` (a non-200 is `docker_api_error`).
pub async fn list_images(
    docker: &Engine<SshDockerConnector>,
    timeout: Duration,
) -> ClusterResult<Vec<Value>> {
    let res = docker
        .request("GET", "/images/json", None, timeout)
        .await
        .map_err(engine_err)?;
    if res.status != 200 {
        return Err(docker_json_error(res.status, &docker_message(&res)));
    }
    if res.body.is_empty() {
        return Ok(Vec::new());
    }
    let v: Value = serde_json::from_slice(&res.body)
        .map_err(|e| ClusterError::new(502, "docker_api_error", e.to_string()))?;
    Ok(v.as_array().cloned().unwrap_or_default())
}

fn repo_tags(img: &Value) -> Vec<String> {
    img.get("RepoTags")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

/// `nodeSlotImage(docker)`: the newest image with a `vm2api/kin-slot-*` tag (the gate is a
/// static binary and only needs a userland to start in).
pub fn newest_slot_image(images: &[Value]) -> Option<String> {
    let mut slot: Vec<&Value> = images
        .iter()
        .filter(|img| {
            repo_tags(img)
                .iter()
                .any(|t| t.starts_with(SLOT_IMAGE_PREFIX))
        })
        .collect();
    // Array.prototype.sort is stable: equal `Created` keep the engine's order.
    let created = |v: &Value| v.get("Created").and_then(Value::as_f64).unwrap_or(0.0);
    slot.sort_by(|a, b| {
        created(b)
            .partial_cmp(&created(a))
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    slot.first().and_then(|img| {
        repo_tags(img)
            .into_iter()
            .find(|t| t.starts_with(SLOT_IMAGE_PREFIX))
    })
}

/// `certSha256(pem)` of the gate's certificate.
pub fn cert_sha256(pem: &[u8]) -> ClusterResult<String> {
    let text = String::from_utf8_lossy(pem);
    let der = pem_to_der(&text).ok_or_else(|| {
        ClusterError::new(
            502,
            "gate_cert_invalid",
            "节点上的 kin-slot-gate 证书无法解析",
        )
    })?;
    Ok(cert_sha256_of_der(&der))
}

/// `readGateCert(client, host)`: up to 20 reads, 250 ms apart.
pub async fn read_gate_cert(
    s: &dyn SshSession,
    host: &NodeHost,
    wait: Duration,
) -> ClusterResult<String> {
    let file = format!("{}/gate/tls/cert.pem", host.root);
    for _ in 0..CERT_WAIT_TRIES {
        let pem = read_remote_file_no_follow(s, &file, Some(16 * 1024)).await?;
        if let Some(p) = pem.filter(|p| !p.is_empty()) {
            return cert_sha256(&p);
        }
        tokio::time::sleep(wait).await;
    }
    Err(ClusterError::new(
        502,
        "gate_cert_missing",
        "节点上的 kin-slot-gate 没有生成证书，查看该容器日志",
    ))
}

/// Result of [`ensure_node_gate`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GateDeploy {
    pub changed: bool,
    /// Blue/green overlap: the spec changed but recreating now would cut the draining
    /// controller's direct streams; retry once the overlap ends.
    pub deferred: bool,
    pub image: String,
    pub cert_sha256: String,
}

/// Inputs Node reads from globals (`fs.readFileSync(gateBin)`, `isOverlap()`).
pub struct GateEnv<'a> {
    pub authority: crate::manager::GateEpoch<'a>,
    /// The gate binary's bytes, or `None` when `gateBin` could not be read.
    pub binary: Option<&'a [u8]>,
    pub gate_bin: &'a str,
    pub overlap: bool,
    pub rng: &'a dyn NameRng,
    /// `CERT_WAIT_MS` (tests shorten it).
    pub cert_wait: Duration,
}

/// `ensureNodeGate({ client, host, docker }, link, gateBin)`. Idempotent: a running gate
/// with the same spec digest is kept.
pub async fn ensure_node_gate(
    s: &dyn SshSession,
    host: &NodeHost,
    docker: &Engine<SshDockerConnector>,
    link: &GateLink,
    env: &GateEnv<'_>,
) -> ClusterResult<GateDeploy> {
    let Some(binary) = env.binary else {
        return Err(ClusterError::new(
            500,
            "gate_binary_missing",
            format!("控制面缺少 {}", env.gate_bin),
        ));
    };
    let images = list_images(docker, Duration::from_millis(15_000)).await?;
    let Some(image_ref) = newest_slot_image(&images) else {
        return Err(ClusterError::new(
            409,
            "gate_image_missing",
            "节点上还没有槽位镜像，先在该节点建一个槽",
        ));
    };
    let body = gate_config_body(host, link);
    let binary_digest = hex::encode(Sha256::digest(binary));
    let (digest, spec) = gate_container(host, &image_ref, &body, &binary_digest);
    let existing = docker
        .inspect_container(GATE_CONTAINER)
        .await
        .map_err(engine_err)?
        .map(|d| to_serde(&d));
    let state = |k: &str| {
        existing
            .as_ref()
            .and_then(|e| e.get("State"))
            .and_then(|st| st.get(k))
            .and_then(Value::as_bool)
            .unwrap_or(false)
    };
    let running = state("Running") && !state("Restarting");
    let label = existing
        .as_ref()
        .and_then(|e| e.pointer("/Config/Labels/kin.gate.cfg"))
        .and_then(Value::as_str);
    let same = label == Some(digest.as_str());
    if running && !same && env.overlap {
        let cert = read_gate_cert(s, host, env.cert_wait).await?;
        return Ok(GateDeploy {
            changed: false,
            deferred: true,
            image: image_ref,
            cert_sha256: cert,
        });
    }
    let mut changed = false;
    if !(running && same) {
        let _permit = env.authority.enter().await?;
        let dir = format!("{}/gate", host.root);
        let tls = format!("{dir}/tls");
        run_remote(
            s,
            &format!(
                "umask 077 && mkdir -p {} && chmod 700 {} {}",
                shell_quote(&tls),
                shell_quote(&dir),
                shell_quote(&tls)
            ),
            None,
            None,
        )
        .await?;
        let sftp = open_sftp(s).await?;
        env.authority.check()?;
        write_body(
            &*sftp,
            env.rng,
            &format!("{dir}/kin-slot-gate"),
            binary,
            0o755,
            None,
            &|| env.authority.current(),
        )
        .await?;
        env.authority.check()?;
        write_body(
            &*sftp,
            env.rng,
            &format!("{dir}/gate.json"),
            body.as_bytes(),
            0o600,
            None,
            &|| env.authority.current(),
        )
        .await?;
        if existing.is_some() {
            env.authority.check()?;
            docker
                .remove_container(GATE_CONTAINER, true, true)
                .await
                .map_err(engine_err)?;
        }
        env.authority.check()?;
        docker
            .create_container(GATE_CONTAINER, &to_js(&spec))
            .await
            .map_err(engine_err)?;
        env.authority.check()?;
        docker
            .container_action(GATE_CONTAINER, "start", None)
            .await
            .map_err(engine_err)?;
        changed = true;
    }
    let cert = read_gate_cert(s, host, env.cert_wait).await?;
    Ok(GateDeploy {
        changed,
        deferred: false,
        image: image_ref,
        cert_sha256: cert,
    })
}

/// `removeNodeGate({ client, host, docker })`.
pub async fn remove_node_gate(
    s: &dyn SshSession,
    host: &NodeHost,
    docker: &Engine<SshDockerConnector>,
    authority: &crate::manager::GateEpoch<'_>,
) -> ClusterResult<()> {
    let exists = docker
        .inspect_container(GATE_CONTAINER)
        .await
        .map_err(engine_err)?
        .is_some();
    let _permit = authority.enter().await?;
    if exists {
        docker
            .remove_container(GATE_CONTAINER, true, true)
            .await
            .map_err(engine_err)?;
    }
    authority.check()?;
    run_remote(
        s,
        &format!("rm -rf {}", shell_quote(&format!("{}/gate", host.root))),
        None,
        None,
    )
    .await?;
    Ok(())
}
