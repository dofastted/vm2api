//! Credentials are one-way read-only (0400) projections from control plane to node, never pulled back.
//! Host writes stay inside bind-mount roots or host-only paths and never follow a final symlink.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::time::Duration;

use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::error::{ClusterError, ClusterResult};
use crate::remote_fs::{
    NameRng, Owner, private_directories_script, read_remote_file_no_follow, remote_file_sha256,
    remote_symlink, run_remote, write_remote_file,
};
use crate::ssh::session::{SshSession, exec_collect, shell_quote};

pub const REMOTE_FILE_MODE: u32 = 0o600;
pub const REMOTE_CREDENTIAL_MODE: u32 = 0o400;
pub const CREDENTIALS: &str = "cli-home/.claude/credentials.json";
pub const LIVE_WRAP_MARKER: &str = "kin-live.digest";
pub const SLOT_BIN_CACHE_MIN_BYTES: u64 = 1024 * 1024;
pub const WRAP_GLIBC_DIR: &str = "glibc239";

const SEED_SETTINGS_FILES: [&str; 4] = [
    "cli-home/.claude/settings.json",
    "cli-home/.claude/claude.setting",
    "cli-home/.claude/kin-seed.json",
    "cli-home/.claude/.claude.json",
];

pub fn slot_file_set(name: &str) -> Vec<&'static str> {
    match name {
        "run" => vec!["run/kernel.json", "run/worker.json", "run/internal.token"],
        "seed" => {
            let mut v = SEED_SETTINGS_FILES.to_vec();
            v.push("machine-id");
            v
        }
        "seed_settings" => SEED_SETTINGS_FILES.to_vec(),
        "telemetry" => {
            let mut v = vec!["run/kernel.json"];
            v.extend(SEED_SETTINGS_FILES);
            v.push("cli-home/.claude/telemetry/egress.json");
            v
        }
        _ => Vec::new(),
    }
}

pub fn remote_slot_path(rel: &str) -> String {
    match rel.strip_prefix("cli-home/.claude/") {
        Some(rest) => format!("claude/{rest}"),
        None => rel.to_string(),
    }
}

/// Acquires the per-slot flock and maintains the generation marker so deferred cleanup cannot wipe a recreated dir.
pub fn prepare_remote_dir_script(
    dir: &str,
    root_owner: Option<Owner>,
    generation: Option<&str>,
) -> String {
    let roots = [
        format!("{dir}/run"),
        format!("{dir}/claude"),
        format!("{dir}/claude/telemetry"),
        format!("{dir}/cli-home"),
    ]
    .iter()
    .map(|r| shell_quote(r))
    .collect::<Vec<_>>()
    .join(" ");
    let bin_dir = shell_quote(&format!("{dir}/slot-bin"));
    let chown = match root_owner {
        Some(o) => format!(
            "chown {}:{} {} {roots} {bin_dir} || exit 1; ",
            o.uid,
            o.gid,
            shell_quote(dir)
        ),
        None => String::new(),
    };
    let private: Vec<String> = ["crag-native-assets", "work", "crag-license"]
        .iter()
        .map(|n| format!("{dir}/run/{n}"))
        .collect();
    let private_script = private_directories_script(&private, root_owner);
    let slot_name = std::path::Path::new(dir.trim_end_matches('/'))
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("slot");
    let lock_path = crate::remote_slot::remote_slot_lock_path(dir, slot_name);
    let marker_file = format!(
        "{}/{}",
        dir.trim_end_matches('/'),
        crate::remote_slot::REMOTE_SLOT_GEN_FILE
    );
    let marker_tmp = format!("{marker_file}.tmp");
    let gen_q = shell_quote(generation.map(str::trim).unwrap_or(""));
    let retired = crate::remote_slot::retired_generation_path(&lock_path, generation.unwrap_or(""));
    format!(
        "set -eu; umask 077; \
         LOCK={lock}; GEN={gen_q}; MF={mf}; MT={mt}; command -v flock >/dev/null 2>&1 || {{ echo LOCK_UNAVAILABLE >&2; exit 1; }}; \
         mkdir -p \"$(dirname \"$LOCK\")\"; exec 9>\"$LOCK\"; flock -w 15 9; \
         if [ -e {retired} ]; then echo MARKER_RETIRED >&2; exit 1; fi; \
         if [ -L \"$MF\" ]; then echo MARKER_NOT_FILE >&2; exit 1; fi; \
         if [ -e \"$MF\" ]; then \
           if [ ! -f \"$MF\" ]; then echo MARKER_NOT_FILE >&2; exit 1; fi; \
           if [ ! -r \"$MF\" ]; then echo MARKER_UNREADABLE >&2; exit 1; fi; \
           CR=$(printf '\\r'); ACT=''; EXTRA=''; R1=99; \
           set +e; \
           {{ IFS= read -r ACT; R1=$?; if [ \"$R1\" -eq 0 ]; then if IFS= read -r EXTRA || [ -n \"$EXTRA\" ]; then R1=2; fi; fi; }} <\"$MF\"; \
           set -e; \
           if [ \"$R1\" -eq 99 ]; then echo MARKER_UNREADABLE >&2; exit 1; fi; \
           if [ \"$R1\" -eq 2 ]; then echo MARKER_MULTILINE >&2; exit 1; fi; \
           ACT=\"${{ACT%$CR}}\"; \
           case \"$ACT\" in *\"$CR\"*) echo MARKER_MULTILINE >&2; exit 1 ;; esac; \
           if [ -z \"$ACT\" ]; then echo MARKER_EMPTY >&2; exit 1; fi; \
           if [ -z \"$GEN\" ]; then printf 'MARKER_UNVERIFIABLE:%s\\n' \"$ACT\" >&2; exit 1; fi; \
           if [ \"$ACT\" != \"$GEN\" ]; then printf 'MARKER_MISMATCH:%s\\n' \"$ACT\" >&2; exit 1; fi; \
         fi; \
         mkdir -p {roots} {bin_dir} || exit 1; \
         chmod 700 {d} {roots} || exit 1; \
         chmod 755 {bin_dir} || exit 1; \
         {chown}{private_script} \
         if [ -L \"$MF\" ]; then echo MARKER_NOT_FILE >&2; exit 1; fi; \
         if [ -L \"$MT\" ]; then rm -f \"$MT\" || exit 1; fi; \
         if [ -n \"$GEN\" ]; then \
           BOUND_GEN=\"$GEN\"; \
           if [ ! -e \"$MF\" ]; then \
             {{ printf '%s\\n' \"$GEN\" > \"$MT\" && chmod 600 \"$MT\" && mv -f \"$MT\" \"$MF\"; }} || exit 1; \
           fi; \
         elif [ ! -e \"$MF\" ]; then \
           BOUND_GEN=$(cat /proc/sys/kernel/random/uuid 2>/dev/null || date +%s%N) || exit 1; \
           if [ -z \"$BOUND_GEN\" ]; then echo MARKER_EMPTY >&2; exit 1; fi; \
           {{ printf '%s\\n' \"$BOUND_GEN\" > \"$MT\" && chmod 600 \"$MT\" && mv -f \"$MT\" \"$MF\"; }} || exit 1; \
         else \
           echo MARKER_UNVERIFIABLE >&2; exit 1; \
         fi; \
         printf 'BOUND_GEN:%s\\n' \"$BOUND_GEN\"",
        lock = shell_quote(&lock_path),
        retired = shell_quote(&retired),
        d = shell_quote(dir),
        mf = shell_quote(&marker_file),
        mt = shell_quote(&marker_tmp),
    )
}

pub fn verify_remote_dir_marker_script(dir: &str, generation: Option<&str>) -> String {
    let marker_file = format!(
        "{}/{}",
        dir.trim_end_matches('/'),
        crate::remote_slot::REMOTE_SLOT_GEN_FILE
    );
    let gen_q = shell_quote(generation.map(str::trim).unwrap_or(""));
    format!(
        "set -eu; GEN={gen_q}; MF={mf}; \
         if [ -L \"$MF\" ]; then echo ERR_NOT_FILE; exit 4; fi; \
         if [ ! -e \"$MF\" ]; then echo ABSENT; exit 2; fi; \
         if [ ! -f \"$MF\" ]; then echo ERR_NOT_FILE; exit 4; fi; \
         if [ ! -r \"$MF\" ]; then echo ERR_READ; exit 4; fi; \
         CR=$(printf '\\r'); ACT=''; EXTRA=''; R1=99; \
         set +e; \
         {{ IFS= read -r ACT; R1=$?; if [ \"$R1\" -eq 0 ]; then if IFS= read -r EXTRA || [ -n \"$EXTRA\" ]; then R1=2; fi; fi; }} <\"$MF\"; \
         set -e; \
         if [ \"$R1\" -eq 99 ]; then echo ERR_READ; exit 4; fi; \
         if [ \"$R1\" -eq 2 ]; then echo ERR_MULTILINE; exit 4; fi; \
         ACT=\"${{ACT%$CR}}\"; \
         case \"$ACT\" in *\"$CR\"*) echo ERR_MULTILINE; exit 4 ;; esac; \
         if [ -z \"$ACT\" ]; then echo ERR_EMPTY; exit 4; fi; \
         if [ -z \"$GEN\" ]; then printf 'ERR_NO_GEN:%s\\n' \"$ACT\"; exit 4; fi; \
         if [ \"$ACT\" != \"$GEN\" ]; then printf 'MISMATCH:%s\\n' \"$ACT\"; exit 3; fi; \
         echo MATCH",
        mf = shell_quote(&marker_file),
    )
}

#[derive(Default)]
pub struct Prepared {
    done: Mutex<HashMap<u64, HashMap<String, String>>>,
}

impl Prepared {
    pub async fn ensure(
        &self,
        s: &dyn SshSession,
        dir: &str,
        vm_id: &str,
        root_owner: Option<Owner>,
        generation: Option<&str>,
    ) -> ClusterResult<()> {
        let req_gen = generation.map(str::trim).filter(|g| !g.is_empty());
        let key = format!("{vm_id}:{}", req_gen.unwrap_or(""));
        let cached_gen = self
            .done
            .lock()
            .get(&s.conn_id())
            .and_then(|d| d.get(&key))
            .cloned();
        if let Some(bound_gen) = cached_gen {
            // Verify the bound generation on cache hits: re-prepare on ABSENT, fail closed on MISMATCH/ERR.
            let verify_script = verify_remote_dir_marker_script(dir, Some(&bound_gen));
            let res = exec_collect(
                s,
                &format!("sh -c {}", shell_quote(&verify_script)),
                Duration::from_millis(10_000),
                64 * 1024,
            )
            .await?;
            let token = res
                .stdout
                .lines()
                .rev()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("");
            if res.code == Some(0) && token == "MATCH" {
                return Ok(());
            }
            if let Some(d) = self.done.lock().get_mut(&s.conn_id()) {
                d.remove(&key);
            }
            if res.code == Some(3) || token.starts_with("MISMATCH:") {
                return Err(ClusterError::new(
                    409,
                    "remote_dir_generation_mismatch",
                    format!("远端槽目录世代标记冲突（{token}），拒绝使用过期缓存覆盖新世代目录"),
                ));
            }
            if res.code != Some(2) || token != "ABSENT" {
                return Err(ClusterError::new(
                    502,
                    "remote_dir_marker_verify_failed",
                    format!(
                        "远端槽目录世代标记校验失败（code={:?}, out={token}, err={}）",
                        res.code,
                        res.stderr.trim()
                    ),
                ));
            }
        }
        let stdout = run_remote(
            s,
            &prepare_remote_dir_script(dir, root_owner, generation),
            Some(Duration::from_millis(20_000)),
            None,
        )
        .await?;
        let bound_gen = stdout
            .lines()
            .rev()
            .find_map(|l| l.trim().strip_prefix("BOUND_GEN:"))
            .map(str::trim)
            .filter(|g| !g.is_empty())
            .ok_or_else(|| {
                ClusterError::new(
                    502,
                    "remote_dir_marker_verify_failed",
                    "远端槽目录初始化未返回有效世代标记，拒绝缓存",
                )
            })?;
        if let Some(expected) = req_gen
            && bound_gen != expected
        {
            return Err(ClusterError::new(
                409,
                "remote_dir_generation_mismatch",
                format!("远端槽目录绑定世代（{bound_gen}）与请求世代（{expected}）不匹配"),
            ));
        }
        self.done
            .lock()
            .entry(s.conn_id())
            .or_default()
            .insert(key, bound_gen.to_owned());
        Ok(())
    }

    pub fn forget(&self, conn_id: u64, vm_id: &str) {
        let prefix = format!("{vm_id}:");
        if let Some(d) = self.done.lock().get_mut(&conn_id) {
            d.retain(|k, _| !k.starts_with(&prefix));
        }
    }

    pub fn forget_vm(&self, vm_id: &str) {
        let prefix = format!("{vm_id}:");
        let mut guard = self.done.lock();
        for d in guard.values_mut() {
            d.retain(|k, _| !k.starts_with(&prefix));
        }
    }
}

pub fn kvm_kernel_selector(kernel: &str) -> String {
    let entry = if kernel == "crag" {
        "/opt/kin-live/crag-kernel"
    } else {
        "/opt/kin-live/kin-kernel"
    };
    format!("#!/bin/sh\nexec {entry} \"$@\"\n")
}

pub fn apply_native_claude_setup_doc(doc: &Value, work_dir: &str) -> Option<(Value, bool)> {
    let obj = doc.as_object()?;
    let mut next = obj.clone();
    let mut changed = false;
    if next.get("hasCompletedOnboarding") != Some(&Value::Bool(true)) {
        next.insert("hasCompletedOnboarding".into(), Value::Bool(true));
        changed = true;
    }
    if !next
        .get("theme")
        .and_then(Value::as_str)
        .is_some_and(|t| !t.is_empty())
    {
        next.insert("theme".into(), Value::from("dark"));
        changed = true;
    }
    let has_projects = matches!(next.get("projects"), Some(Value::Object(_)));
    let mut projects = match next.get("projects") {
        Some(Value::Object(p)) => p.clone(),
        _ => serde_json::Map::new(),
    };
    if !has_projects {
        changed = true;
    }
    let wd = if work_dir.is_empty() {
        "/run/kin/work"
    } else {
        work_dir
    };
    for folder in [wd, "/home/kincli"] {
        let current = projects.get(folder);
        let valid = matches!(current, Some(Value::Object(_)));
        if valid
            && current.and_then(|c| c.get("hasTrustDialogAccepted")) == Some(&Value::Bool(true))
        {
            continue;
        }
        let mut entry = match current {
            Some(Value::Object(c)) => c.clone(),
            _ => serde_json::Map::new(),
        };
        entry.insert("hasTrustDialogAccepted".into(), Value::Bool(true));
        projects.insert(folder.to_string(), Value::Object(entry));
        changed = true;
    }
    next.insert("projects".into(), Value::Object(projects));
    Some((Value::Object(next), changed))
}

#[derive(Clone, Debug)]
pub struct BinFile {
    pub rel: String,
    pub body: Option<Vec<u8>>,
    pub src: Option<PathBuf>,
    pub mode: u32,
    pub sha256: Option<String>,
}

impl BinFile {
    fn size(&self) -> u64 {
        match (&self.body, &self.src) {
            (Some(b), _) => b.len() as u64,
            (None, Some(p)) => std::fs::metadata(p).map(|m| m.len()).unwrap_or(0),
            _ => 0,
        }
    }
    fn data(&self) -> ClusterResult<Vec<u8>> {
        match (&self.body, &self.src) {
            (Some(b), _) => Ok(b.clone()),
            (None, Some(p)) => std::fs::read(p).map_err(|e| {
                ClusterError::new(500, "slot_payload_missing", format!("{}：{e}", p.display()))
            }),
            _ => Ok(Vec::new()),
        }
    }
}

#[derive(Default)]
pub struct ShaMemo {
    map: Mutex<HashMap<PathBuf, (u64, i128, String)>>,
}

impl ShaMemo {
    pub fn with_sha(&self, f: &BinFile) -> ClusterResult<BinFile> {
        if f.sha256.is_some() {
            return Ok(f.clone());
        }
        let mut out = f.clone();
        if let Some(b) = &f.body {
            out.sha256 = Some(hex::encode(Sha256::digest(b)));
            return Ok(out);
        }
        let Some(p) = &f.src else { return Ok(out) };
        let meta = std::fs::metadata(p).map_err(|e| {
            ClusterError::new(500, "slot_payload_missing", format!("{}：{e}", p.display()))
        })?;
        let mtime = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i128)
            .unwrap_or(-1);
        if let Some((sz, mt, sha)) = self.map.lock().get(p) {
            if *sz == meta.len() && *mt == mtime {
                out.sha256 = Some(sha.clone());
                return Ok(out);
            }
        }
        let sha = hex::encode(Sha256::digest(f.data()?));
        self.map
            .lock()
            .insert(p.clone(), (meta.len(), mtime, sha.clone()));
        out.sha256 = Some(sha);
        Ok(out)
    }
}

pub fn slot_bin_cache_dir(root: &str) -> String {
    format!("{root}/store/slot-bin-cache")
}

pub fn slot_bin_cache_copy_script(
    cache: &str,
    sha256: &str,
    target: &str,
    mode: u32,
    owner: Option<Owner>,
) -> String {
    let blob = shell_quote(&format!("{cache}/{sha256}"));
    let dir = shell_quote(&target[..target.rfind('/').unwrap_or(0)]);
    let chown = owner
        .map(|o| format!(" && chown {}:{} \"$t\"", o.uid, o.gid))
        .unwrap_or_default();
    [
        format!("t={dir}/.kin-cache-$$.tmp"),
        format!(
            "[ -f {blob} ] && [ \"$(sha256sum < {blob} | cut -c1-64)\" = {} ] || exit 3",
            shell_quote(sha256)
        ),
        format!(
            "if cp {blob} \"$t\" && chmod {:o} \"$t\"{chown} && mv -f \"$t\" {}; then exit 0; fi",
            mode & 0o7777,
            shell_quote(target)
        ),
        "rm -f \"$t\"; exit 4".to_string(),
    ]
    .join("\n")
}

pub fn slot_bin_cache_store_script(cache: &str, sha256: &str, source: &str) -> String {
    let dir = shell_quote(cache);
    let blob = shell_quote(&format!("{cache}/{sha256}"));
    [
        format!("umask 022 && mkdir -p {dir} && chmod 755 {dir} || exit 1"),
        format!("[ -f {blob} ] && exit 0"),
        format!("t={dir}/.kin-$$.tmp"),
        format!(
            "if cp {} \"$t\" && [ \"$(sha256sum < \"$t\" | cut -c1-64)\" = {} ] && chmod 644 \"$t\" && mv -f \"$t\" {blob}; then exit 0; fi",
            shell_quote(source),
            shell_quote(sha256)
        ),
        "rm -f \"$t\"; exit 1".to_string(),
    ]
    .join("\n")
}

fn write_timeout(size: u64) -> Duration {
    if size > 32 * 1024 * 1024 {
        Duration::from_millis(15 * 60 * 1000)
    } else {
        Duration::from_millis(60_000)
    }
}

pub async fn publish_slot_bin_files(
    s: &dyn SshSession,
    rng: &dyn NameRng,
    memo: &ShaMemo,
    remote: &str,
    files: &[BinFile],
    owner: Option<Owner>,
    cache: Option<&str>,
) -> ClusterResult<(Vec<String>, usize, usize)> {
    let mut hashed = Vec::new();
    for f in files {
        hashed.push(memo.with_sha(f)?);
    }
    let mut remote_sha = HashMap::new();
    for f in &hashed {
        remote_sha.insert(
            f.rel.clone(),
            remote_file_sha256(s, &format!("{remote}/{}", f.rel)).await?,
        );
    }
    let changed: Vec<&BinFile> = hashed
        .iter()
        .filter(|f| f.sha256.is_none() || remote_sha.get(&f.rel).cloned().flatten() != f.sha256)
        .collect();
    let mut cached = 0;
    let sftp = crate::gate::open_sftp(s).await?;
    for f in &changed {
        let target = format!("{remote}/{}", f.rel);
        let size = f.size();
        let cacheable = cache.is_some() && size >= SLOT_BIN_CACHE_MIN_BYTES;
        if cacheable && f.src.is_some() {
            if let (Some(c), Some(sha)) = (cache, f.sha256.as_deref()) {
                let r = run_remote(
                    s,
                    &slot_bin_cache_copy_script(c, sha, &target, f.mode, owner),
                    Some(Duration::from_millis(120_000)),
                    None,
                )
                .await;
                if r.is_ok() {
                    cached += 1;
                    continue;
                }
            }
        }
        let data = f.data()?;
        write_remote_file(
            &*sftp,
            rng,
            &target,
            &data,
            f.mode,
            owner,
            Some(write_timeout(data.len() as u64)),
        )
        .await?;
        if cacheable {
            if let (Some(c), Some(sha)) = (cache, f.sha256.as_deref()) {
                let _ = run_remote(
                    s,
                    &slot_bin_cache_store_script(c, sha, &target),
                    Some(Duration::from_millis(120_000)),
                    None,
                )
                .await;
            }
        }
    }
    let written = changed.iter().map(|f| f.rel.clone()).collect();
    Ok((written, hashed.len() - changed.len(), cached))
}

#[allow(clippy::too_many_arguments)]
pub async fn push_live_wrap(
    s: &dyn SshSession,
    rng: &dyn NameRng,
    memo: &ShaMemo,
    slot_dir: &str,
    root: &str,
    owner: Option<Owner>,
    files: Result<Option<Vec<BinFile>>, (String, String)>,
    skip_current: bool,
) -> ClusterResult<Result<Value, (String, String)>> {
    let files = match files {
        Ok(Some(f)) => f,
        Ok(None) => {
            return Ok(Ok(
                serde_json::json!({"ok": true, "pushed": false, "skipped": "missing"}),
            ));
        }
        Err(e) => return Ok(Err(e)),
    };
    let remote = format!("{slot_dir}/slot-bin");
    let mut hashed = Vec::new();
    for f in &files {
        hashed.push(memo.with_sha(f)?);
    }
    let listing: String = hashed
        .iter()
        .map(|f| {
            format!(
                "{} {:o} {}\n",
                f.rel,
                f.mode,
                f.sha256.as_deref().unwrap_or("")
            )
        })
        .collect();
    let digest = hex::encode(Sha256::digest(listing.as_bytes()));
    let marker = format!("{remote}/{LIVE_WRAP_MARKER}");
    if skip_current {
        let cur = read_remote_file_no_follow(s, &marker, None).await?;
        if cur.is_some_and(|b| crate::ssh::text::js_trim(&String::from_utf8_lossy(&b)) == digest) {
            return Ok(Ok(
                serde_json::json!({"ok": true, "pushed": false, "digest": digest}),
            ));
        }
    }
    let mut nested: Vec<String> = Vec::new();
    for f in &hashed {
        if let Some(i) = f.rel.rfind('/') {
            let d = f.rel[..i].to_string();
            if !nested.contains(&d) {
                nested.push(d);
            }
        }
    }
    if !nested.is_empty() {
        let quoted = nested
            .iter()
            .map(|r| shell_quote(&format!("{remote}/{r}")))
            .collect::<Vec<_>>()
            .join(" ");
        let chown = owner
            .map(|o| format!(" && chown {}:{} {quoted}", o.uid, o.gid))
            .unwrap_or_default();
        run_remote(
            s,
            &format!("umask 022 && mkdir -p {quoted} && chmod 755 {quoted}{chown}"),
            Some(Duration::from_millis(20_000)),
            None,
        )
        .await?;
    }
    let cache = slot_bin_cache_dir(root);
    let (written, skipped, cached) =
        publish_slot_bin_files(s, rng, memo, &remote, &hashed, owner, Some(&cache)).await?;
    let sftp = crate::gate::open_sftp(s).await?;
    write_remote_file(
        &*sftp,
        rng,
        &marker,
        format!("{digest}\n").as_bytes(),
        0o644,
        owner,
        Some(Duration::from_millis(60_000)),
    )
    .await?;
    Ok(Ok(serde_json::json!({
        "ok": true, "pushed": !written.is_empty(), "digest": digest,
        "written": written, "skipped": skipped, "cached": cached,
    })))
}

#[allow(clippy::too_many_arguments)]
pub async fn push_crag_slot(
    s: &dyn SshSession,
    rng: &dyn NameRng,
    memo: &ShaMemo,
    slot_dir: &str,
    root: &str,
    owner: Option<Owner>,
    payload: Option<(Vec<BinFile>, String)>,
    seccomp: &[u8],
) -> ClusterResult<Value> {
    let Some((files, digest)) = payload else {
        return Ok(serde_json::json!({"ok": true, "pushed": false, "skipped": "missing"}));
    };
    let remote = format!("{slot_dir}/slot-bin");
    let marker = format!("{remote}/crag.digest");
    let sftp = crate::gate::open_sftp(s).await?;
    write_remote_file(
        &*sftp,
        rng,
        &format!("{slot_dir}/crag-v2-seccomp.json"),
        seccomp,
        0o644,
        owner,
        None,
    )
    .await?;
    let mut dirs: BTreeSet<String> = BTreeSet::new();
    for f in &files {
        if let Some(i) = f.rel.rfind('/').filter(|i| *i > 0) {
            dirs.insert(format!("{remote}/{}", &f.rel[..i]));
        }
    }
    if !dirs.is_empty() {
        let quoted = dirs
            .iter()
            .map(|d| shell_quote(d))
            .collect::<Vec<_>>()
            .join(" ");
        let chown = owner
            .map(|o| format!(" && chown {}:{} {quoted}", o.uid, o.gid))
            .unwrap_or_default();
        run_remote(
            s,
            &format!("umask 022 && mkdir -p {quoted} && chmod 755 {quoted}{chown}"),
            Some(Duration::from_millis(20_000)),
            None,
        )
        .await?;
    }
    let _ = run_remote(
        s,
        &format!(
            "find {} -name '.kin-*.tmp' -type f -delete",
            shell_quote(&remote)
        ),
        Some(Duration::from_millis(20_000)),
        None,
    )
    .await;
    let cache = slot_bin_cache_dir(root);
    let (written, skipped, cached) =
        publish_slot_bin_files(s, rng, memo, &remote, &files, owner, Some(&cache)).await?;
    write_remote_file(
        &*sftp,
        rng,
        &marker,
        format!("{digest}\n").as_bytes(),
        0o644,
        owner,
        Some(Duration::from_millis(60_000)),
    )
    .await?;
    Ok(serde_json::json!({
        "ok": true, "pushed": !written.is_empty(), "digest": digest,
        "written": written, "skipped": skipped, "cached": cached,
    }))
}

pub async fn push_kvm_kernel_selector(
    s: &dyn SshSession,
    rng: &dyn NameRng,
    slot_dir: &str,
    owner: Option<Owner>,
    kernel: &str,
) -> ClusterResult<()> {
    let dir = format!("{slot_dir}/cli-home/.kin");
    run_remote(
        s,
        &private_directories_script(std::slice::from_ref(&dir), owner),
        Some(Duration::from_millis(20_000)),
        None,
    )
    .await?;
    let sftp = crate::gate::open_sftp(s).await?;
    write_remote_file(
        &*sftp,
        rng,
        &format!("{dir}/kin-kernel"),
        kvm_kernel_selector(kernel).as_bytes(),
        0o755,
        owner,
        Some(Duration::from_millis(60_000)),
    )
    .await
}

pub async fn accept_remote_native_claude_setup(
    s: &dyn SshSession,
    rng: &dyn NameRng,
    slot_dir: &str,
    owner: Option<Owner>,
    work_dir: &str,
) -> ClusterResult<bool> {
    let target = format!("{slot_dir}/claude/.claude.json");
    let existing = read_remote_file_no_follow(s, &target, None).await?;
    let doc = match &existing {
        Some(b) => match serde_json::from_slice::<Value>(b) {
            Ok(v) => v,
            Err(_) => return Ok(false),
        },
        None => Value::Object(Default::default()),
    };
    let Some((next, changed)) = apply_native_claude_setup_doc(&doc, work_dir) else {
        return Ok(false);
    };
    if existing.is_some() && !changed {
        return Ok(false);
    }
    let sftp = crate::gate::open_sftp(s).await?;
    let body = format!("{}\n", serde_json::to_string(&next).unwrap_or_default());
    write_remote_file(
        &*sftp,
        rng,
        &target,
        body.as_bytes(),
        REMOTE_FILE_MODE,
        owner,
        None,
    )
    .await?;
    Ok(true)
}

pub fn strip_slot_credential_email_bytes(raw: &[u8]) -> (bool, Vec<u8>) {
    let Ok(mut doc) = serde_json::from_slice::<Value>(raw) else {
        return (false, raw.to_vec());
    };
    if !doc.is_object() {
        return (false, raw.to_vec());
    }
    let keys = ["email", "emailAddress", "email_address"];
    let mut changed = false;
    let mut strip = |v: Option<&mut Value>| {
        if let Some(Value::Object(m)) = v {
            for k in keys {
                if m.shift_remove(k).is_some() {
                    changed = true;
                }
            }
        }
    };
    strip(Some(&mut doc));
    strip(doc.get_mut("claudeAiOauth"));
    strip(doc.get_mut("anthropicApiKey"));
    if !changed {
        return (false, raw.to_vec());
    }
    (
        true,
        format!(
            "{}\n",
            vm2_slot::jscompat_local::json::stringify_pretty(&crate::js::to_js(&doc))
        )
        .into_bytes(),
    )
}

#[allow(clippy::too_many_arguments)]
pub async fn push_slot_credentials(
    s: &dyn SshSession,
    rng: &dyn NameRng,
    local_slot_dir: &Path,
    remote: &str,
    owner: Option<Owner>,
    codex: bool,
) -> ClusterResult<(bool, bool)> {
    let local = local_slot_dir.join(CREDENTIALS);
    let Ok(raw) = std::fs::read(&local) else {
        return Ok((false, false));
    };
    let (changed, data) = strip_slot_credential_email_bytes(&raw);
    let sftp = crate::gate::open_sftp(s).await?;
    write_remote_file(
        &*sftp,
        rng,
        &format!("{remote}/{}", remote_slot_path(CREDENTIALS)),
        &data,
        REMOTE_CREDENTIAL_MODE,
        owner,
        None,
    )
    .await?;
    if !codex {
        remote_symlink(
            &*sftp,
            rng,
            "credentials.json",
            &format!("{remote}/claude/.credentials.json"),
        )
        .await?;
        for rel in ["cli-home/.claude/.claude.json", "cli-home/.claude.json"] {
            let p = local_slot_dir.join(rel);
            let Ok(bytes) = std::fs::read(&p) else {
                continue;
            };
            let _ = write_remote_file(
                &*sftp,
                rng,
                &format!("{remote}/{}", remote_slot_path(rel)),
                &bytes,
                REMOTE_FILE_MODE,
                owner,
                None,
            )
            .await;
        }
    }
    Ok((true, changed))
}

pub const WIPE_CREDENTIAL_PATHS: &[(&str, &str)] = &[
    ("credentials", "claude/credentials.json"),
    ("credentials_alias", "claude/.credentials.json"),
    ("claude_profile", "claude/.claude.json"),
    ("home_claude_profile", "cli-home/.claude.json"),
    ("crag_v3_continuations", "claude/crag-v3-continuations"),
    ("telemetry", "claude/telemetry"),
    ("crag_sessions", "run/work/.crag-sessions"),
    ("telemetry_upload_log", "run/telemetry-upload.log"),
];

pub async fn wipe_slot_credentials(
    s: &dyn SshSession,
    remote_slot_dir: &str,
) -> ClusterResult<Vec<String>> {
    let dir = remote_slot_dir.trim_end_matches('/');
    if dir.is_empty() || !dir.starts_with('/') || dir.split('/').any(|c| c == "..") {
        return Err(ClusterError::new(
            400,
            "invalid_remote_slot_dir",
            format!("非法的远端槽位目录：{remote_slot_dir}"),
        ));
    }
    let mut lines = Vec::with_capacity(WIPE_CREDENTIAL_PATHS.len() + 1);
    lines.push("set -e".to_string());
    for (label, rel) in WIPE_CREDENTIAL_PATHS {
        let target = shell_quote(&format!("{dir}/{rel}"));
        let lbl = shell_quote(label);
        lines.push(format!(
            "if [ -e {target} ] || [ -L {target} ]; then rm -rf -- {target}; printf '%s\\n' {lbl}; fi"
        ));
    }
    let script = lines.join("\n");
    let out = run_remote(s, &script, Some(Duration::from_millis(20_000)), None).await?;
    let cleared: Vec<String> = out
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_string)
        .collect();
    Ok(cleared)
}

pub async fn migrate_claude_dir(
    s: &dyn SshSession,
    rng: &dyn NameRng,
    remote: &str,
    owner: Option<Owner>,
) -> ClusterResult<()> {
    let dest = format!("{remote}/{}", remote_slot_path(CREDENTIALS));
    if read_remote_file_no_follow(s, &dest, None).await?.is_some() {
        return Ok(());
    }
    let legacy = format!("{remote}/cli-home/.claude");
    let real_dir = run_remote(
        s,
        &format!(
            "[ -d {} ] && [ ! -L {} ]",
            shell_quote(&legacy),
            shell_quote(&legacy)
        ),
        None,
        None,
    )
    .await
    .is_ok();
    if !real_dir {
        return Ok(());
    }
    let old = read_remote_file_no_follow(s, &format!("{remote}/{CREDENTIALS}"), None)
        .await
        .ok()
        .flatten();
    let Some(old) = old.filter(|o| !o.is_empty()) else {
        return Ok(());
    };
    let sftp = crate::gate::open_sftp(s).await?;
    write_remote_file(
        &*sftp,
        rng,
        &dest,
        &strip_slot_credential_email_bytes(&old).1,
        0o600,
        owner,
        None,
    )
    .await
}

const MAX_FILE_BYTES: u64 = 64 * 1024;
const MAX_FILES: usize = 256;

const DMI_SECRET_NAMES: [&str; 4] = [
    "product_uuid",
    "product_serial",
    "board_serial",
    "chassis_serial",
];

fn remote_computer_file_mode(rel: &str) -> u32 {
    if let Some(name) = rel
        .strip_prefix("dmi/id/")
        .or_else(|| rel.strip_prefix("system/dmi/id/"))
    {
        if DMI_SECRET_NAMES.contains(&name) {
            return 0o400;
        }
    }
    if rel.starts_with("persona/usr/local/bin/")
        || rel.starts_with("persona/bin/")
        || rel.starts_with("persona/sbin/")
    {
        return 0o755;
    }
    0o644
}

fn collect_recursive_regular(
    root: &Path,
    prefix: &str,
    out: &mut Vec<(String, Vec<u8>)>,
    max_total: usize,
) {
    let Ok(meta) = std::fs::symlink_metadata(root) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }
    for name in sorted_names(root).unwrap_or_default() {
        if out.len() >= max_total || name.is_empty() || name.starts_with('.') {
            continue;
        }
        let child = root.join(&name);
        let rel = if prefix.is_empty() {
            name.clone()
        } else {
            format!("{prefix}/{name}")
        };
        let Ok(cm) = std::fs::symlink_metadata(&child) else {
            continue;
        };
        if cm.file_type().is_symlink() {
            continue;
        }
        if cm.is_dir() {
            collect_recursive_regular(&child, &rel, out, max_total);
        } else if cm.is_file() && cm.len() <= MAX_FILE_BYTES {
            if let Ok(b) = std::fs::read(&child) {
                out.push((rel, b));
            }
        }
    }
}

fn regular_file(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && m.len() <= MAX_FILE_BYTES)
}

pub fn local_regular_etc_names(fingerprint_dir: &Path) -> Vec<String> {
    let etc = fingerprint_dir.join("system").join("etc");
    crate::node_spec::OPTIONAL_REGULAR_ETC_FILES
        .iter()
        .filter(|n| regular_file(&etc.join(n)))
        .map(|n| n.to_string())
        .collect()
}

fn sorted_names(dir: &Path) -> Option<Vec<String>> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .collect();
    v.sort();
    Some(v)
}

pub fn local_managed_settings_files(fingerprint_dir: &Path) -> Vec<(String, Vec<u8>)> {
    let rel = crate::node_spec::MANAGED_SETTINGS_D_REL;
    let dir = fingerprint_dir.join("system").join(rel);
    match std::fs::symlink_metadata(&dir) {
        Ok(m) if m.is_dir() => {}
        _ => return Vec::new(),
    }
    let mut out = Vec::new();
    for name in sorted_names(&dir).unwrap_or_default() {
        if name.is_empty() || name.starts_with('.') || !name.ends_with(".json") {
            continue;
        }
        let f = dir.join(&name);
        if !regular_file(&f) {
            continue;
        }
        if let Ok(b) = std::fs::read(&f) {
            out.push((format!("{rel}/{name}"), b));
        }
    }
    out
}

pub fn local_computer_files(fingerprint_dir: &Path) -> Option<Vec<(String, Vec<u8>)>> {
    let system = fingerprint_dir.join("system");
    let mut out = Vec::new();
    for (rel, file) in [
        ("etc/kin-computer", true),
        ("dmi/id", false),
        ("hardware", false),
    ] {
        let local = system.join(rel);
        if file {
            if !regular_file(&local) {
                return None;
            }
            out.push((rel.to_string(), std::fs::read(&local).ok()?));
            continue;
        }
        if !std::fs::symlink_metadata(&local).ok()?.is_dir() {
            return None;
        }
        let files: Vec<String> = sorted_names(&local)?
            .into_iter()
            .filter(|n| regular_file(&local.join(n)))
            .collect();
        if files.is_empty() {
            return None;
        }
        for n in files {
            out.push((format!("{rel}/{n}"), std::fs::read(local.join(&n)).ok()?));
        }
    }
    for name in local_regular_etc_names(fingerprint_dir) {
        out.push((
            format!("etc/{name}"),
            std::fs::read(system.join("etc").join(&name)).ok()?,
        ));
    }
    let proc_dir = system.join("proc");
    if std::fs::symlink_metadata(&proc_dir).is_ok_and(|m| m.is_dir()) {
        for n in sorted_names(&proc_dir).unwrap_or_default() {
            let f = proc_dir.join(&n);
            if regular_file(&f) {
                if let Ok(b) = std::fs::read(&f) {
                    out.push((format!("proc/{n}"), b));
                }
            }
        }
    }
    for top in [
        "slot-machine-profile.json",
        "macos_persona.json",
        "SystemVersion.plist",
    ] {
        let f = fingerprint_dir.join(top);
        if regular_file(&f) {
            if let Ok(b) = std::fs::read(&f) {
                out.push((top.to_string(), b));
            }
        }
    }
    collect_recursive_regular(
        &fingerprint_dir.join("persona"),
        "persona",
        &mut out,
        MAX_FILES,
    );
    out.extend(local_managed_settings_files(fingerprint_dir));
    (out.len() <= MAX_FILES).then_some(out)
}

pub async fn push_cluster_computer(
    s: &dyn SshSession,
    rng: &dyn NameRng,
    files: Vec<(String, Vec<u8>)>,
    runtime_etc: Option<(String, String)>,
    remote_dir: &str,
    owner: Option<Owner>,
) -> ClusterResult<bool> {
    let mut all = files;
    let has_rt = runtime_etc.is_some();
    if let Some((p, g)) = runtime_etc {
        all.push(("runtime-etc/passwd".into(), p.into_bytes()));
        all.push(("runtime-etc/group".into(), g.into_bytes()));
    }
    let root = format!("{remote_dir}/computer");
    let ms = crate::node_spec::MANAGED_SETTINGS_D_REL;
    let has_managed = all.iter().any(|(r, _)| r.starts_with(&format!("{ms}/")));
    let mut dirs_set: BTreeSet<String> = [
        root.clone(),
        format!("{root}/etc"),
        format!("{root}/dmi"),
        format!("{root}/dmi/id"),
        format!("{root}/hardware"),
    ]
    .into_iter()
    .collect();
    if has_managed {
        dirs_set.insert(format!("{root}/Library/Application Support/ClaudeCode"));
        dirs_set.insert(format!("{root}/{ms}"));
    }
    if has_rt {
        dirs_set.insert(format!("{root}/runtime-etc"));
    }
    for (rel, _) in &all {
        if let Some(parent) = Path::new(rel).parent() {
            let mut cur = String::new();
            for comp in parent.components() {
                if let std::path::Component::Normal(seg) = comp {
                    if !cur.is_empty() {
                        cur.push('/');
                    }
                    cur.push_str(&seg.to_string_lossy());
                    dirs_set.insert(format!("{root}/{cur}"));
                }
            }
        }
    }
    let q = dirs_set
        .iter()
        .map(|d| shell_quote(d))
        .collect::<Vec<_>>()
        .join(" ");
    let chown = owner
        .map(|o| format!(" && chown {}:{} {q}", o.uid, o.gid))
        .unwrap_or_default();
    run_remote(
        s,
        &format!(
            "rm -rf {} {} {} {} {} && umask 022 && mkdir -p {q} && chmod 755 {q}{chown}",
            shell_quote(&format!("{root}/dmi/id")),
            shell_quote(&format!("{root}/hardware")),
            shell_quote(&format!("{root}/persona")),
            shell_quote(&format!("{root}/{ms}")),
            shell_quote(&format!("{root}/runtime-etc")),
        ),
        Some(Duration::from_millis(20_000)),
        None,
    )
    .await?;
    let sftp = crate::gate::open_sftp(s).await?;
    for (rel, data) in &all {
        write_remote_file(
            &*sftp,
            rng,
            &format!("{root}/{rel}"),
            data,
            remote_computer_file_mode(rel),
            owner,
            None,
        )
        .await?;
    }
    Ok(true)
}

pub fn local_kvm_fingerprint_files(fingerprint_dir: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for name in [
        "hardware.json",
        "qemu-smbios.args",
        "smbios-type3.bin",
        "identity.json",
        "slot-machine-profile.json",
        "slot-hardware-manifest.json",
        "macos_persona.json",
        "SystemVersion.plist",
    ] {
        let p = fingerprint_dir.join(name);
        if regular_file(&p) {
            if let Ok(b) = std::fs::read(&p) {
                out.push((name.to_string(), b));
            }
        }
    }
    let system_etc = fingerprint_dir.join("system").join("etc");
    for name in ["os-release", "debian_version", "timezone", "localtime"] {
        let p = system_etc.join(name);
        if regular_file(&p) {
            if let Ok(b) = std::fs::read(&p) {
                out.push((format!("system/etc/{name}"), b));
            }
        }
    }
    let proc_dir = fingerprint_dir.join("system").join("proc");
    for name in ["boot_id", "cpuinfo", "meminfo"] {
        let p = proc_dir.join(name);
        if regular_file(&p) {
            if let Ok(b) = std::fs::read(&p) {
                out.push((format!("system/proc/{name}"), b));
            }
        }
    }
    collect_recursive_regular(
        &fingerprint_dir.join("system").join("dmi"),
        "system/dmi",
        &mut out,
        MAX_FILES,
    );
    collect_recursive_regular(
        &fingerprint_dir.join("system").join("hardware"),
        "system/hardware",
        &mut out,
        MAX_FILES,
    );
    collect_recursive_regular(&fingerprint_dir.join("dmi"), "dmi", &mut out, MAX_FILES);
    collect_recursive_regular(&fingerprint_dir.join("proc"), "proc", &mut out, MAX_FILES);
    let preset_dir = system_etc.join("claude-code").join("managed-settings.d");
    if let Some(names) = sorted_names(&preset_dir) {
        for name in names {
            if !name.ends_with(".json") {
                continue;
            }
            let p = preset_dir.join(&name);
            if regular_file(&p) {
                if let Ok(b) = std::fs::read(&p) {
                    out.push((
                        format!("system/etc/claude-code/managed-settings.d/{name}"),
                        b,
                    ));
                }
            }
        }
    }
    collect_recursive_regular(
        &fingerprint_dir.join("persona"),
        "persona",
        &mut out,
        MAX_FILES,
    );
    if out.len() > MAX_FILES {
        out.truncate(MAX_FILES);
    }
    out
}

pub async fn push_cluster_kvm_fingerprint(
    s: &dyn SshSession,
    rng: &dyn NameRng,
    files: Vec<(String, Vec<u8>)>,
    remote_dir: &str,
    owner: Option<Owner>,
) -> ClusterResult<bool> {
    if files.is_empty() {
        return Ok(false);
    }
    let root = format!("{remote_dir}/kvm/fingerprint");
    let mut dirs_set: BTreeSet<String> = [root.clone()].into_iter().collect();
    for (rel, _) in &files {
        if let Some(parent) = Path::new(rel).parent() {
            let mut cur = String::new();
            for comp in parent.components() {
                if let std::path::Component::Normal(seg) = comp {
                    if !cur.is_empty() {
                        cur.push('/');
                    }
                    cur.push_str(&seg.to_string_lossy());
                    dirs_set.insert(format!("{root}/{cur}"));
                }
            }
        }
    }
    let q = dirs_set
        .iter()
        .map(|d| shell_quote(d))
        .collect::<Vec<_>>()
        .join(" ");
    let chown = owner
        .map(|o| format!(" && chown {}:{} {q}", o.uid, o.gid))
        .unwrap_or_default();
    run_remote(
        s,
        &format!("umask 022 && mkdir -p {q} && chmod 755 {q}{chown}"),
        Some(Duration::from_millis(20_000)),
        None,
    )
    .await?;
    let sftp = crate::gate::open_sftp(s).await?;
    for (rel, data) in &files {
        write_remote_file(
            &*sftp,
            rng,
            &format!("{root}/{rel}"),
            data,
            remote_computer_file_mode(rel),
            owner,
            None,
        )
        .await?;
    }
    Ok(true)
}

pub fn render_slot_passwd_group(
    username: &str,
    uid: u32,
    gid: u32,
    home: &str,
) -> (String, String) {
    const PASSWD: [&str; 20] = [
        "root:x:0:0:root:/root:/bin/bash",
        "daemon:x:1:1:daemon:/usr/sbin:/usr/sbin/nologin",
        "bin:x:2:2:bin:/bin:/usr/sbin/nologin",
        "sys:x:3:3:sys:/dev:/usr/sbin/nologin",
        "sync:x:4:65534:sync:/bin:/bin/sync",
        "games:x:5:60:games:/usr/games:/usr/sbin/nologin",
        "man:x:6:12:man:/var/cache/man:/usr/sbin/nologin",
        "lp:x:7:7:lp:/var/spool/lpd:/usr/sbin/nologin",
        "mail:x:8:8:mail:/var/mail:/usr/sbin/nologin",
        "news:x:9:9:news:/var/spool/news:/usr/sbin/nologin",
        "uucp:x:10:10:uucp:/var/spool/uucp:/usr/sbin/nologin",
        "proxy:x:13:13:proxy:/bin:/usr/sbin/nologin",
        "www-data:x:33:33:www-data:/var/www:/usr/sbin/nologin",
        "backup:x:34:34:backup:/var/backups:/usr/sbin/nologin",
        "list:x:38:38:Mailing List Manager:/var/list:/usr/sbin/nologin",
        "irc:x:39:39:ircd:/run/ircd:/usr/sbin/nologin",
        "_apt:x:42:65534::/nonexistent:/usr/sbin/nologin",
        "nobody:x:65534:65534:nobody:/nonexistent:/usr/sbin/nologin",
        "messagebus:x:100:101::/nonexistent:/usr/sbin/nologin",
        "sshd:x:101:65534::/run/sshd:/usr/sbin/nologin",
    ];
    let (u, g) = (uid.to_string(), gid.to_string());
    let mut pw: Vec<String> = PASSWD
        .iter()
        .filter(|l| {
            let p: Vec<&str> = l.split(':').collect();
            !(p[0] == "kincli" || p[0] == username || p[2] == "999" || p[3] == "987" || p[2] == u)
        })
        .map(|l| l.to_string())
        .collect();
    pw.push(format!("{username}:x:{u}:{g}::{home}:/bin/bash"));
    let mut gr: Vec<String> = render_default_groups()
        .into_iter()
        .filter_map(|l| {
            let p: Vec<&str> = l.split(':').collect();
            if p.len() < 4 || p[0] == "kincli" || p[0] == username || p[2] == "987" || p[2] == g {
                return None;
            }
            let members: Vec<&str> = p[3]
                .split(',')
                .map(str::trim)
                .filter(|m| !m.is_empty() && *m != "kincli" && *m != username)
                .collect();
            Some(format!("{}:{}:{}:{}", p[0], p[1], p[2], members.join(",")))
        })
        .collect();
    gr.push(format!("{username}:x:{g}:"));
    (
        format!("{}\n", pw.join("\n")),
        format!("{}\n", gr.join("\n")),
    )
}

fn render_default_groups() -> Vec<String> {
    DEFAULT_GROUP_LINES.iter().map(|s| s.to_string()).collect()
}

pub const DEFAULT_GROUP_LINES: &[&str] = &[
    "root:x:0:",
    "daemon:x:1:",
    "bin:x:2:",
    "sys:x:3:",
    "adm:x:4:",
    "tty:x:5:",
    "disk:x:6:",
    "lp:x:7:",
    "mail:x:8:",
    "news:x:9:",
    "uucp:x:10:",
    "man:x:12:",
    "proxy:x:13:",
    "kmem:x:15:",
    "dialout:x:20:",
    "fax:x:21:",
    "voice:x:22:",
    "cdrom:x:24:",
    "floppy:x:25:",
    "tape:x:26:",
    "sudo:x:27:",
    "audio:x:29:",
    "dip:x:30:",
    "www-data:x:33:",
    "backup:x:34:",
    "operator:x:37:",
    "list:x:38:",
    "irc:x:39:",
    "src:x:40:",
    "shadow:x:42:",
    "utmp:x:43:",
    "video:x:44:",
    "sasl:x:45:",
    "plugdev:x:46:",
    "staff:x:50:",
    "games:x:60:",
    "users:x:100:",
    "messagebus:x:101:",
    "nogroup:x:65534:",
];

#[cfg(test)]
mod kvm_fp_tests {
    use super::*;

    #[test]
    fn local_kvm_fingerprint_files_collects_hardware_smbios_etc_and_preset() {
        let dir = std::env::temp_dir().join(format!("kin-kvm-fp-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("system/etc/claude-code/managed-settings.d")).unwrap();
        std::fs::write(dir.join("hardware.json"), b"{}").unwrap();
        std::fs::write(
            dir.join("qemu-smbios.args"),
            b"-uuid 11111111-1111-4111-8111-111111111111\n",
        )
        .unwrap();
        std::fs::write(dir.join("system/etc/os-release"), b"ID=debian\n").unwrap();
        std::fs::write(dir.join("system/etc/timezone"), b"Asia/Tokyo\n").unwrap();
        std::fs::write(dir.join("system/etc/localtime"), b"TZif2").unwrap();
        std::fs::write(
            dir.join("system/etc/claude-code/managed-settings.d/10-slot-preset.json"),
            b"{\"env\":{\"TZ\":\"Asia/Tokyo\"}}",
        )
        .unwrap();

        let files = local_kvm_fingerprint_files(&dir);
        let rels: Vec<&str> = files.iter().map(|(r, _)| r.as_str()).collect();
        for expected in [
            "hardware.json",
            "qemu-smbios.args",
            "system/etc/os-release",
            "system/etc/timezone",
            "system/etc/localtime",
            "system/etc/claude-code/managed-settings.d/10-slot-preset.json",
        ] {
            assert!(
                rels.contains(&expected),
                "missing expected KVM fingerprint file {expected}; got {rels:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn p0_n1_prepare_remote_dir_script_passes_posix_sh_syntax_for_both_owners() {
        for owner in [
            None,
            Some(Owner {
                uid: 1000,
                gid: 1000,
            }),
        ] {
            for generation in [None, Some("gen-2026-01-01-1")] {
                let script =
                    prepare_remote_dir_script("/tmp/kin-test-slots/slot-1", owner, generation);
                let out = std::process::Command::new("sh")
                    .arg("-n")
                    .arg("-c")
                    .arg(&script)
                    .output()
                    .expect("spawn sh -n");
                assert!(
                    out.status.success(),
                    "prepare_remote_dir_script failed `sh -n` (owner={owner:?}, gen={generation:?}): stderr={}",
                    String::from_utf8_lossy(&out.stderr)
                );
                let verify =
                    verify_remote_dir_marker_script("/tmp/kin-test-slots/slot-1", generation);
                let vout = std::process::Command::new("sh")
                    .arg("-n")
                    .arg("-c")
                    .arg(&verify)
                    .output()
                    .expect("spawn sh -n verify");
                assert!(
                    vout.status.success(),
                    "verify_remote_dir_marker_script failed `sh -n`: stderr={}",
                    String::from_utf8_lossy(&vout.stderr)
                );
            }
        }
    }

    #[tokio::test]
    async fn p0_n1_and_n2_cold_prepared_ensure_and_same_connection_reset_rewrite_marker() {
        use crate::error::SshError;
        use crate::ssh::session::{BoxFut, BoxIo, ExecChannel};
        use crate::ssh::sftp::Sftp;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        struct LocalShSession {
            id: u64,
            execs: AtomicUsize,
        }

        impl SshSession for LocalShSession {
            fn conn_id(&self) -> u64 {
                self.id
            }
            fn exec(&self, command: &str) -> BoxFut<'_, Result<ExecChannel, SshError>> {
                let cmd = command.to_owned();
                self.execs.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    let out = std::process::Command::new("sh")
                        .arg("-c")
                        .arg(&cmd)
                        .output()
                        .map_err(|e| SshError::new(e.to_string()))?;
                    let (mut a, b) = tokio::io::duplex(64 * 1024);
                    tokio::io::AsyncWriteExt::write_all(&mut a, &out.stdout)
                        .await
                        .ok();
                    drop(a);
                    let (mut ea, eb) = tokio::io::duplex(64 * 1024);
                    tokio::io::AsyncWriteExt::write_all(&mut ea, &out.stderr)
                        .await
                        .ok();
                    drop(ea);
                    let (tx, rx) = tokio::sync::oneshot::channel();
                    let _ = tx.send(out.status.code().map(i64::from));
                    Ok(ExecChannel {
                        io: Box::new(b),
                        stderr: Box::new(eb),
                        exit: rx,
                    })
                })
            }
            fn streamlocal(&self, _: &str) -> BoxFut<'_, Result<BoxIo, SshError>> {
                Box::pin(async { Err(SshError::new("unused")) })
            }
            fn direct_tcpip(&self, _: &str, _: u16) -> BoxFut<'_, Result<BoxIo, SshError>> {
                Box::pin(async { Err(SshError::new("unused")) })
            }
            fn sftp(&self) -> BoxFut<'_, Result<Arc<dyn Sftp>, SshError>> {
                Box::pin(async { Err(SshError::new("unused")) })
            }
            fn is_closed(&self) -> bool {
                false
            }
            fn closed(&self) -> BoxFut<'_, ()> {
                Box::pin(async {})
            }
            fn close(&self) {}
        }

        let has_flock = std::process::Command::new("sh")
            .arg("-c")
            .arg("command -v flock >/dev/null 2>&1")
            .status()
            .is_ok_and(|s| s.success());
        if !has_flock {
            return;
        }

        let root = std::env::temp_dir().join(format!(
            "kin-n1-n2-prep-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let slot_dir = root.join("slot-reset-1");
        let dir_s = slot_dir.to_string_lossy().to_string();
        let marker = slot_dir.join(crate::remote_slot::REMOTE_SLOT_GEN_FILE);

        let prepared = Prepared::default();
        let sess = LocalShSession {
            id: 77,
            execs: AtomicUsize::new(0),
        };

        prepared
            .ensure(&sess, &dir_s, "slot-reset-1", None, Some("gen-1"))
            .await
            .expect("cold Prepared::ensure must succeed");
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "gen-1");

        let missing_dir = root.join("slot-missing-dir");
        let missing_verify = verify_remote_dir_marker_script(&missing_dir.to_string_lossy(), None);
        let mv_out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&missing_verify)
            .output()
            .unwrap();
        assert_eq!(
            mv_out.status.code(),
            Some(2),
            "P1-4: missing marker with empty generation must exit 2 (not 0!)"
        );
        assert_eq!(String::from_utf8_lossy(&mv_out.stdout).trim(), "ABSENT");

        std::fs::write(&marker, "gen-2\n").unwrap();
        let mismatch_err = prepared
            .ensure(&sess, &dir_s, "slot-reset-1", None, Some("gen-1"))
            .await
            .expect_err("P1-4: stale cached gen-1 observing gen-2 must fail closed");
        assert_eq!(mismatch_err.code, "remote_dir_generation_mismatch");
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            "gen-2",
            "P1-4: stale cached gen-1 MUST NOT overwrite gen-2 on disk!"
        );
        let cold_err = prepared
            .ensure(&sess, &dir_s, "slot-reset-1", None, Some("gen-1"))
            .await
            .expect_err("P1-4: cold stale gen-1 must also refuse overwriting gen-2");
        assert!(
            cold_err.message.contains("MARKER_MISMATCH:gen-2"),
            "expected MARKER_MISMATCH:gen-2, got: {cold_err:?}"
        );
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "gen-2");

        std::fs::remove_dir_all(&slot_dir).unwrap();
        prepared
            .ensure(&sess, &dir_s, "slot-reset-1", None, Some("gen-1"))
            .await
            .expect("ensure after wipe must detect ABSENT and recreate");
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "gen-1");
        std::fs::remove_dir_all(&slot_dir).unwrap();
        prepared
            .ensure(&sess, &dir_s, "slot-reset-1", None, Some("gen-1"))
            .await
            .expect("cached ensure after wipe must detect ABSENT and recreate");
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "gen-1");

        prepared.forget_vm("slot-reset-1");
        std::fs::remove_dir_all(&slot_dir).unwrap();
        prepared
            .ensure(&sess, &dir_s, "slot-reset-1", None, Some("gen-2"))
            .await
            .expect("authorized fresh creation with gen-2 must succeed");
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "gen-2");

        let empty_slot = root.join("slot-empty-marker");
        std::fs::create_dir_all(&empty_slot).unwrap();
        let empty_marker = empty_slot.join(crate::remote_slot::REMOTE_SLOT_GEN_FILE);
        std::fs::write(&empty_marker, b"").unwrap();
        let empty_script =
            prepare_remote_dir_script(&empty_slot.to_string_lossy(), None, Some("gen-1"));
        let empty_out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&empty_script)
            .output()
            .unwrap();
        assert!(
            !empty_out.status.success(),
            "Round 10 P1-2: cold prepare against 0-byte marker must fail closed"
        );
        assert!(
            String::from_utf8_lossy(&empty_out.stderr).contains("MARKER_EMPTY"),
            "expected MARKER_EMPTY stderr, got: {}",
            String::from_utf8_lossy(&empty_out.stderr)
        );
        let empty_err = prepared
            .ensure(
                &sess,
                &empty_slot.to_string_lossy(),
                "slot-empty-marker",
                None,
                Some("gen-1"),
            )
            .await
            .expect_err("Prepared::ensure must fail closed on 0-byte marker");
        assert!(empty_err.message.contains("MARKER_EMPTY"));

        let no_gen_script = prepare_remote_dir_script(&dir_s, None, None);
        let no_gen_out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&no_gen_script)
            .output()
            .unwrap();
        assert!(
            !no_gen_out.status.success(),
            "Round 10 P1-2: cold prepare with no generation against existing marker must fail closed"
        );
        assert!(
            String::from_utf8_lossy(&no_gen_out.stderr).contains("MARKER_UNVERIFIABLE:gen-2"),
            "expected MARKER_UNVERIFIABLE:gen-2 stderr, got: {}",
            String::from_utf8_lossy(&no_gen_out.stderr)
        );

        let dangle_slot = root.join("slot-dangle");
        std::fs::create_dir_all(&dangle_slot).unwrap();
        let dangle_marker = dangle_slot.join(crate::remote_slot::REMOTE_SLOT_GEN_FILE);
        let nonexistent_target = root.join("does-not-exist-target");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&nonexistent_target, &dangle_marker).unwrap();
        for gen_arg in [Some("G1"), None] {
            let sc = prepare_remote_dir_script(&dangle_slot.to_string_lossy(), None, gen_arg);
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(&sc)
                .output()
                .unwrap();
            assert!(
                !out.status.success(),
                "Round 11 P1-2: dangling symlink must fail cold script for gen={gen_arg:?}"
            );
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("MARKER_NOT_FILE"),
                "expected MARKER_NOT_FILE for dangling symlink, got: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let meta = std::fs::symlink_metadata(&dangle_marker).unwrap();
            assert!(
                meta.file_type().is_symlink(),
                "Round 11 P1-2: dangling symlink must remain untouched"
            );
            assert_eq!(
                std::fs::read_link(&dangle_marker).unwrap(),
                nonexistent_target
            );
        }
        let dangle_verify =
            verify_remote_dir_marker_script(&dangle_slot.to_string_lossy(), Some("G1"));
        let dv_out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&dangle_verify)
            .output()
            .unwrap();
        assert_eq!(dv_out.status.code(), Some(4));
        assert_eq!(
            String::from_utf8_lossy(&dv_out.stdout).trim(),
            "ERR_NOT_FILE"
        );

        let ml_slot = root.join("slot-multiline");
        std::fs::create_dir_all(&ml_slot).unwrap();
        let ml_marker = ml_slot.join(crate::remote_slot::REMOTE_SLOT_GEN_FILE);
        std::fs::write(&ml_marker, b"G\n1\n").unwrap();
        let ml_cold = prepare_remote_dir_script(&ml_slot.to_string_lossy(), None, Some("G1"));
        let ml_cold_out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&ml_cold)
            .output()
            .unwrap();
        assert!(
            !ml_cold_out.status.success(),
            "Round 11 P1-2: multi-line marker must fail cold script"
        );
        assert!(
            String::from_utf8_lossy(&ml_cold_out.stderr).contains("MARKER_MULTILINE"),
            "expected MARKER_MULTILINE, got: {}",
            String::from_utf8_lossy(&ml_cold_out.stderr)
        );
        let ml_verify = verify_remote_dir_marker_script(&ml_slot.to_string_lossy(), Some("G1"));
        let ml_verify_out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&ml_verify)
            .output()
            .unwrap();
        assert_eq!(ml_verify_out.status.code(), Some(4));
        assert_eq!(
            String::from_utf8_lossy(&ml_verify_out.stdout).trim(),
            "ERR_MULTILINE"
        );

        let empty_init_slot = root.join("slot-empty-gen-init");
        let empty_init_s = empty_init_slot.to_string_lossy().to_string();
        let empty_init_marker = empty_init_slot.join(crate::remote_slot::REMOTE_SLOT_GEN_FILE);
        prepared
            .ensure(&sess, &empty_init_s, "slot-empty-gen-init", None, None)
            .await
            .expect("empty-gen cold init on fresh dir must succeed");
        let minted = std::fs::read_to_string(&empty_init_marker)
            .unwrap()
            .trim()
            .to_owned();
        assert!(!minted.is_empty());
        prepared
            .ensure(&sess, &empty_init_s, "slot-empty-gen-init", None, None)
            .await
            .expect("cache hit with unchanged minted generation must succeed");
        std::fs::write(&empty_init_marker, "G2\n").unwrap();
        let replaced_err = prepared
            .ensure(&sess, &empty_init_s, "slot-empty-gen-init", None, None)
            .await
            .expect_err("Round 11 P1-2: cache hit after empty-gen init must reject G2 replacement");
        assert_eq!(replaced_err.code, "remote_dir_generation_mismatch");
        assert_eq!(
            std::fs::read_to_string(&empty_init_marker).unwrap().trim(),
            "G2",
            "G2 marker must remain untouched"
        );

        let run_file_slot = root.join("slot-run-is-file");
        std::fs::create_dir_all(&run_file_slot).unwrap();
        std::fs::write(run_file_slot.join("run"), b"blocker").unwrap();
        let rf_s = run_file_slot.to_string_lossy().to_string();
        let rf_script = prepare_remote_dir_script(&rf_s, None, Some("G1"));
        let rf_out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&rf_script)
            .output()
            .unwrap();
        assert!(
            !rf_out.status.success(),
            "Round 12 P1-3: `run` as regular file must exit non-zero"
        );
        assert!(
            !String::from_utf8_lossy(&rf_out.stdout).contains("BOUND_GEN:"),
            "Round 12 P1-3: failed dir prep must NOT print BOUND_GEN:; stdout={}",
            String::from_utf8_lossy(&rf_out.stdout)
        );
        assert!(
            prepared
                .ensure(&sess, &rf_s, "slot-run-is-file", None, Some("G1"))
                .await
                .is_err(),
            "Round 12 P1-3: Prepared::ensure must fail on `run` regular file"
        );
        assert!(
            !prepared
                .done
                .lock()
                .get(&sess.conn_id())
                .is_some_and(|m| m.contains_key("slot-run-is-file:G1")),
            "Round 12 P1-3: failed prepare must NOT populate Prepared cache"
        );

        for (idx, gen_opt) in [Some("G1"), None].into_iter().enumerate() {
            let tmp_dir_slot = root.join(format!("slot-mt-is-dir-{idx}"));
            let mt_dir =
                tmp_dir_slot.join(format!("{}.tmp", crate::remote_slot::REMOTE_SLOT_GEN_FILE));
            std::fs::create_dir_all(&mt_dir).unwrap();
            let td_s = tmp_dir_slot.to_string_lossy().to_string();
            let td_script = prepare_remote_dir_script(&td_s, None, gen_opt);
            let td_out = std::process::Command::new("sh")
                .arg("-c")
                .arg(&td_script)
                .output()
                .unwrap();
            assert!(
                !td_out.status.success(),
                "Round 12 P1-3: .kin-slot-gen.tmp as directory must exit non-zero (gen={gen_opt:?})"
            );
            assert!(
                !String::from_utf8_lossy(&td_out.stdout).contains("BOUND_GEN:"),
                "Round 12 P1-3: failed marker write must NOT print BOUND_GEN:; stdout={}",
                String::from_utf8_lossy(&td_out.stdout)
            );
            let slot_id = format!("slot-mt-is-dir-{idx}");
            assert!(
                prepared
                    .ensure(&sess, &td_s, &slot_id, None, gen_opt)
                    .await
                    .is_err(),
                "Round 12 P1-3: Prepared::ensure must fail when .kin-slot-gen.tmp is a dir"
            );
            let cache_key = format!("{slot_id}:{}", gen_opt.unwrap_or(""));
            assert!(
                !prepared
                    .done
                    .lock()
                    .get(&sess.conn_id())
                    .is_some_and(|m| m.contains_key(&cache_key)),
                "Round 12 P1-3: failed marker write must NOT cache {cache_key}"
            );
        }

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn local_kvm_fingerprint_files_preserves_persona_exec_and_dmi_secret_modes() {
        let root =
            std::env::temp_dir().join(format!("vm2-cluster-fp-modes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let fp = root.join("vms/vm-mode/kvm/fingerprint");
        std::fs::create_dir_all(fp.join("system/dmi/id")).unwrap();
        std::fs::create_dir_all(fp.join("system/hardware")).unwrap();
        std::fs::create_dir_all(fp.join("system/proc")).unwrap();
        std::fs::create_dir_all(fp.join("system/etc")).unwrap();
        std::fs::create_dir_all(fp.join("persona/usr/local/bin")).unwrap();
        std::fs::create_dir_all(fp.join("persona/usr/local/lib/kin-persona")).unwrap();
        std::fs::write(
            fp.join("system/dmi/id/product_uuid"),
            "11111111-2222-3333-4444-555555555555\n",
        )
        .unwrap();
        std::fs::write(fp.join("system/dmi/id/chassis_type"), "3\n").unwrap();
        std::fs::write(fp.join("system/hardware/cpu_brand"), "Intel Core\n").unwrap();
        std::fs::write(fp.join("system/proc/cpuinfo"), "processor\t: 0\n").unwrap();
        std::fs::write(fp.join("system/etc/debian_version"), "12.9\n").unwrap();
        std::fs::write(fp.join("smbios-type3.bin"), b"\x03\x15\x00\x03").unwrap();
        std::fs::write(fp.join("slot-machine-profile.json"), "{}\n").unwrap();
        std::fs::write(fp.join("macos_persona.json"), "{}\n").unwrap();
        std::fs::write(fp.join("persona/usr/local/bin/ioreg"), "#!/bin/sh\n").unwrap();
        std::fs::write(
            fp.join("persona/usr/local/lib/kin-persona/helper.py"),
            "# py\n",
        )
        .unwrap();

        let files = local_kvm_fingerprint_files(&fp);
        let has = |rel: &str| files.iter().any(|(r, _)| r == rel);
        for rel in [
            "system/dmi/id/product_uuid",
            "system/dmi/id/chassis_type",
            "system/hardware/cpu_brand",
            "system/proc/cpuinfo",
            "system/etc/debian_version",
            "smbios-type3.bin",
            "slot-machine-profile.json",
            "macos_persona.json",
            "persona/usr/local/bin/ioreg",
            "persona/usr/local/lib/kin-persona/helper.py",
        ] {
            assert!(has(rel), "missing collected file {rel}");
        }
        assert_eq!(
            remote_computer_file_mode("system/dmi/id/product_uuid"),
            0o400
        );
        assert_eq!(
            remote_computer_file_mode("system/dmi/id/chassis_type"),
            0o644
        );
        assert_eq!(remote_computer_file_mode("dmi/id/product_uuid"), 0o400);
        assert_eq!(remote_computer_file_mode("system/proc/cpuinfo"), 0o644);
        assert_eq!(
            remote_computer_file_mode("system/etc/debian_version"),
            0o644
        );
        assert_eq!(
            remote_computer_file_mode("persona/usr/local/bin/ioreg"),
            0o755
        );
        assert_eq!(
            remote_computer_file_mode("persona/usr/local/lib/kin-persona/helper.py"),
            0o644
        );

        let _ = std::fs::remove_dir_all(&root);
    }
}
