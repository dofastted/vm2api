//! CRAG subscription files on a node (`cluster/crag-subscription-files.mjs`), the cluster
//! half of vm2-crag's `SubscriptionHost::publish_cluster_binding`.
//!
//! `<slot>/subscription-license/{device.json,registration.code}` (0600, slot owner on a root
//! session) and `<slot>/subscription-host/{host_id,entitlement.code}` (0644): staged next to
//! their targets, then swapped in one remote command under a `sync-pending` marker, so the
//! slot sees a mixed set for milliseconds instead of four SFTP round trips. A digest per
//! (connection, slot) skips unchanged rewrites; a fresh controller first asks the node what it
//! already holds instead of raising `sync-pending` on a live stream.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use sha2::{Digest, Sha256};

use crate::error::ClusterResult;
use crate::remote_fs::{NameRng, Owner, private_directories_script, run_remote, write_remote_file};
use crate::ssh::session::{SshSession, shell_quote};

/// `CRAG_HOST_MOUNT`.
pub const CRAG_HOST_MOUNT: &str = concat!("/run", "/kin", "/crag-host");
const SEP: &str = "--kin-subscription-file--";

/// `clusterSubscriptionBinds(remoteDir)`.
pub fn cluster_subscription_binds(remote_dir: &str) -> [String; 2] {
    [
        format!("{remote_dir}/subscription-host:{CRAG_HOST_MOUNT}:ro"),
        format!(
            "{remote_dir}/subscription-license:{}:ro",
            concat!("/run", "/kin", "/crag-license")
        ),
    ]
}

/// `hasClusterSubscriptionBinds(container, remoteDir)`.
pub fn has_cluster_subscription_binds(binds: &[String], remote_dir: &str) -> bool {
    cluster_subscription_binds(remote_dir)
        .iter()
        .all(|b| binds.contains(b))
}

/// `{ device, permit, hostId, entitlement }` (`readCragClusterSubscription`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubscriptionFiles {
    pub device: String,
    pub permit: String,
    pub host_id: String,
    pub entitlement: String,
}

impl SubscriptionFiles {
    /// `sha256(JSON.stringify(files))` with Node's key order.
    pub fn digest(&self) -> String {
        let j = serde_json::json!({
            "device": self.device, "permit": self.permit, "hostId": self.host_id, "entitlement": self.entitlement,
        });
        hex::encode(Sha256::digest(j.to_string().as_bytes()))
    }
}

/// The `publishedMatches` script.
pub fn published_matches_script(host_dir: &str, license_dir: &str) -> String {
    let paths = [
        format!("{license_dir}/device.json"),
        format!("{license_dir}/registration.code"),
        format!("{host_dir}/host_id"),
        format!("{host_dir}/entitlement.code"),
    ];
    let mut parts = vec![format!(
        "test ! -e {}",
        shell_quote(&format!("{host_dir}/sync-pending"))
    )];
    for p in &paths {
        parts.push(format!(
            "printf '%s\\n' {} && cat {}",
            shell_quote(SEP),
            shell_quote(p)
        ));
    }
    parts.join(" && ")
}

/// `publishedMatches(client, hostDir, licenseDir, files)`: any read failure means "no".
pub async fn published_matches(
    s: &dyn SshSession,
    host_dir: &str,
    license_dir: &str,
    f: &SubscriptionFiles,
) -> bool {
    let Ok(out) = run_remote(
        s,
        &published_matches_script(host_dir, license_dir),
        Some(Duration::from_millis(8000)),
        None,
    )
    .await
    else {
        return false;
    };
    let expected: String = [&f.device, &f.permit, &f.host_id, &f.entitlement]
        .iter()
        .map(|d| format!("{SEP}\n{d}\n"))
        .collect();
    out == expected
}

/// Per (connection, slot root) publication state.
#[derive(Default)]
struct Record {
    digest: Option<String>,
}

/// (connection id, slot root) → publication record.
type RecordMap = BTreeMap<(u64, String), Arc<tokio::sync::Mutex<Record>>>;

#[derive(Default)]
pub struct Publications {
    records: Mutex<RecordMap>,
}

impl Publications {
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn record(&self, conn: u64, root: &str) -> Arc<tokio::sync::Mutex<Record>> {
        self.records
            .lock()
            .entry((conn, root.to_string()))
            .or_default()
            .clone()
    }

    /// `publishClusterSubscription(projectRoot, vm, session, { force })`. `files` = the slot's
    /// subscription files (`None` → nothing to publish, `Ok(false)`). `slot_root` =
    /// `remoteSlotDir(host, vm.id)`; `owner` = the slot owner on a root SSH session.
    #[allow(clippy::too_many_arguments)]
    pub async fn publish(
        &self,
        s: &dyn SshSession,
        rng: &dyn NameRng,
        slot_root: &str,
        owner: Option<Owner>,
        files: Option<&SubscriptionFiles>,
        force: bool,
    ) -> ClusterResult<bool> {
        let rec = self.record(s.conn_id(), slot_root);
        // Publications of one slot on one connection run one after another (`record.pending`).
        let mut rec = rec.lock().await;
        let Some(f) = files else { return Ok(false) };
        let host_dir = format!("{slot_root}/subscription-host");
        let license_dir = format!("{slot_root}/subscription-license");
        let marker = format!("{host_dir}/sync-pending");
        let digest = f.digest();
        if !force && rec.digest.as_deref() == Some(digest.as_str()) {
            return Ok(true);
        }
        if !force && rec.digest.is_none() && published_matches(s, &host_dir, &license_dir, f).await
        {
            rec.digest = Some(digest);
            return Ok(true);
        }
        rec.digest = None;
        run_remote(
            s,
            &format!(
                "umask 077 && {} {} chmod 755 {}",
                private_directories_script(std::slice::from_ref(&license_dir), owner),
                private_directories_script(std::slice::from_ref(&host_dir), None),
                shell_quote(&host_dir)
            ),
            Some(Duration::from_millis(8000)),
            None,
        )
        .await?;
        let sftp = s.sftp().await.map_err(|e| {
            crate::ClusterError::new(502, "sftp_failed", format!("打开 SFTP 失败：{}", e.message))
        })?;
        let targets: [(String, &str, u32, Option<Owner>); 4] = [
            (
                format!("{license_dir}/device.json"),
                &f.device,
                0o600,
                owner,
            ),
            (
                format!("{license_dir}/registration.code"),
                &f.permit,
                0o600,
                owner,
            ),
            (format!("{host_dir}/host_id"), &f.host_id, 0o644, None),
            (
                format!("{host_dir}/entitlement.code"),
                &f.entitlement,
                0o644,
                None,
            ),
        ];
        for (file, data, mode, o) in &targets {
            write_remote_file(
                &*sftp,
                rng,
                &format!("{file}.new"),
                format!("{data}\n").as_bytes(),
                *mode,
                *o,
                Some(Duration::from_millis(8000)),
            )
            .await?;
        }
        let swap = targets
            .iter()
            .map(|(file, ..)| {
                format!(
                    "mv -f {} {}",
                    shell_quote(&format!("{file}.new")),
                    shell_quote(file)
                )
            })
            .collect::<Vec<_>>()
            .join(" && ");
        run_remote(
            s,
            &format!(
                "printf 'pending\\n' > {m} && chmod 644 {m} && {swap} && rm -f {m}",
                m = shell_quote(&marker)
            ),
            Some(Duration::from_millis(8000)),
            None,
        )
        .await?;
        rec.digest = Some(digest);
        Ok(true)
    }
}
