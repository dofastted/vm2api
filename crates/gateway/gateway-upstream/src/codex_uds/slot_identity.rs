//! Codex slot identity resolution and envelope option injection.

use compact_str::CompactString;
use dashmap::DashMap;
use gateway_platform::codex_oauth::{
    CodexKernelEnvelope, DEFAULT_CODEX_ORIGINATOR, inject_codex_client_metadata,
};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

const MAX_CODEX_IDENTITY_CACHE_ENTRIES: usize = 4096;

#[cfg(unix)]
type FileStamp = (u64, u64, u64, i64, i64);

#[cfg(not(unix))]
type FileStamp = (u64, Option<std::time::SystemTime>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct IdentityFilesFingerprint {
    installation_id: Option<FileStamp>,
    profile: Option<FileStamp>,
    vm_record: Option<FileStamp>,
}

#[derive(Clone, Debug)]
struct CachedCodexSlotIdentity {
    fingerprint: IdentityFilesFingerprint,
    identity: Option<ResolvedCodexSlotIdentity>,
}

static CODEX_IDENTITY_CACHE: LazyLock<DashMap<(PathBuf, CompactString), CachedCodexSlotIdentity>> =
    LazyLock::new(DashMap::new);

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((
            meta.dev(),
            meta.ino(),
            meta.size(),
            meta.mtime(),
            meta.mtime_nsec(),
        ))
    }
    #[cfg(not(unix))]
    {
        Some((meta.len(), meta.modified().ok()))
    }
}

/// Resolved Codex slot identity derived from `<project_root>/data/computers/<account_ref>/computer-profile.json`
/// (1:1 with `codex-kernel-supervisor.mjs:resolveCodexIdentity` & `codex-kernel-client.mjs:prepareCodexEnvelope`).
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedCodexSlotIdentity {
    pub device_id: Option<String>,
    pub client_environment: Option<serde_json::Value>,
    pub telemetry_runtime: Option<serde_json::Value>,
}

fn looks_like_uuid_str(value: &str) -> bool {
    let trimmed = value.trim();
    if trimmed.len() != 36 {
        return false;
    }
    let expected = [8, 4, 4, 4, 12];
    let mut parts = trimmed.split('-');
    for want in expected {
        let Some(p) = parts.next() else {
            return false;
        };
        if p.len() != want || !p.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
    }
    parts.next().is_none()
}

fn normalize_codex_distro_id(raw: Option<&str>) -> Option<&'static str> {
    let s = raw?.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    if s.contains("ubuntu") {
        Some("ubuntu")
    } else if s.contains("debian") {
        Some("debian")
    } else if s.contains("fedora") {
        Some("fedora")
    } else {
        None
    }
}

fn normalize_codex_version_id(raw: Option<&str>, distro_id: &str) -> String {
    if let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) {
        // Match leading numeric semantic version (`^\d+(?:\.\d+){0,2}`) just like Node `normalizeSemanticVersionId`.
        let mut collected: Vec<&str> = Vec::new();
        for part in s.split('.') {
            if collected.len() >= 3 || part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit())
            {
                break;
            }
            collected.push(part);
        }
        if !collected.is_empty() {
            return collected.join(".");
        }
    }
    match distro_id {
        "debian" => "12".to_owned(),
        "fedora" => "41".to_owned(),
        _ => "24.04".to_owned(),
    }
}

fn first_non_empty_str<'a>(candidates: &[Option<&'a str>]) -> Option<&'a str> {
    candidates
        .iter()
        .copied()
        .flatten()
        .map(str::trim)
        .find(|s| !s.is_empty())
}

fn read_slot_installation_id_file(project_root: &Path, account_ref: &str) -> Option<String> {
    let path = project_root
        .join("vms")
        .join(account_ref)
        .join("run")
        .join("codex-installation-id");
    let raw = std::fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    looks_like_uuid_str(trimmed).then(|| trimmed.to_owned())
}

fn read_vm_record_json(project_root: &Path, account_ref: &str) -> Option<serde_json::Value> {
    let path = project_root.join("vms").join(format!("{account_ref}.json"));
    let raw = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn vm_installation_id(vm: &serde_json::Value) -> Option<String> {
    [&vm["codex"]["installation_id"], &vm["device_id"]]
        .into_iter()
        .filter_map(serde_json::Value::as_str)
        .map(str::trim)
        .find(|id| looks_like_uuid_str(id))
        .map(str::to_owned)
}

fn derive_identity_from_computer_profile(
    profile: &serde_json::Value,
    fallback_device_id: Option<&str>,
) -> Option<ResolvedCodexSlotIdentity> {
    let profile_obj = profile.as_object()?;
    let dev = profile_obj.get("device").and_then(|v| v.as_object());
    let explicit_env = profile_obj
        .get("codex")
        .and_then(|v| v.get("client_environment"))
        .and_then(|v| v.as_object());

    let profile_install = dev
        .and_then(|d| d.get("installation_id"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| looks_like_uuid_str(s))
        .map(str::to_owned);
    let device_id = profile_install.or_else(|| {
        fallback_device_id
            .map(str::trim)
            .filter(|s| looks_like_uuid_str(s))
            .map(str::to_owned)
    });

    let distro_id = normalize_codex_distro_id(
        explicit_env
            .and_then(|e| e.get("os_release"))
            .and_then(|o| o.get("id"))
            .and_then(|v| v.as_str()),
    )
    .or_else(|| {
        normalize_codex_distro_id(first_non_empty_str(&[
            dev.and_then(|d| d.get("os_release"))
                .and_then(|o| o.get("id"))
                .and_then(|v| v.as_str()),
            dev.and_then(|d| d.get("os_id")).and_then(|v| v.as_str()),
            dev.and_then(|d| d.get("distro")).and_then(|v| v.as_str()),
            dev.and_then(|d| d.get("os_name")).and_then(|v| v.as_str()),
            dev.and_then(|d| d.get("source_profile"))
                .and_then(|v| v.as_str()),
        ]))
    })
    .unwrap_or("ubuntu");

    let version_id = normalize_codex_version_id(
        first_non_empty_str(&[
            explicit_env
                .and_then(|e| e.get("os_release"))
                .and_then(|o| o.get("version_id"))
                .and_then(|v| v.as_str()),
            dev.and_then(|d| d.get("os_release"))
                .and_then(|o| o.get("version_id"))
                .and_then(|v| v.as_str()),
            dev.and_then(|d| d.get("os_version"))
                .and_then(|v| v.as_str()),
            dev.and_then(|d| d.get("version_id"))
                .and_then(|v| v.as_str()),
        ]),
        distro_id,
    );

    let machine = first_non_empty_str(&[
        explicit_env
            .and_then(|e| e.get("machine"))
            .and_then(|v| v.as_str()),
        dev.and_then(|d| d.get("machine")).and_then(|v| v.as_str()),
        dev.and_then(|d| d.get("arch")).and_then(|v| v.as_str()),
    ])
    .map(|m| {
        if m.eq_ignore_ascii_case("aarch64") || m.eq_ignore_ascii_case("arm64") {
            "aarch64"
        } else {
            "x86_64"
        }
    })
    .unwrap_or("x86_64");

    let term = first_non_empty_str(&[
        explicit_env
            .and_then(|e| e.get("term"))
            .and_then(|v| v.as_str()),
        dev.and_then(|d| d.get("term")).and_then(|v| v.as_str()),
    ])
    .unwrap_or("xterm-256color");

    let mut client_env = serde_json::Map::new();
    client_env.insert(
        "os_release".into(),
        serde_json::json!({
            "id": distro_id,
            "version_id": version_id,
        }),
    );
    client_env.insert("machine".into(), serde_json::json!(machine));
    client_env.insert("term".into(), serde_json::json!(term));
    if let Some(tp) = explicit_env
        .and_then(|e| e.get("term_program"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        client_env.insert("term_program".into(), serde_json::json!(tp));
    }
    if let Some(tpv) = explicit_env
        .and_then(|e| e.get("term_program_version"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        client_env.insert("term_program_version".into(), serde_json::json!(tpv));
    }

    let telemetry_runtime = serde_json::json!({
        "runtime_os": "linux",
        "runtime_os_version": version_id,
        "runtime_arch": machine,
    });

    Some(ResolvedCodexSlotIdentity {
        device_id,
        client_environment: Some(serde_json::Value::Object(client_env)),
        telemetry_runtime: Some(telemetry_runtime),
    })
}

/// Resolve a Codex slot's `client_environment`, `telemetry_runtime`, and `installation_id`
/// from `<project_root>/data/computers/<account_ref>/computer-profile.json` (with fallback to
/// `vms/<account_ref>/run/codex-installation-id` and `vms/<account_ref>.json`).
pub fn resolve_codex_slot_identity(
    project_root: &Path,
    account_ref: &str,
) -> Option<ResolvedCodexSlotIdentity> {
    let slot_id = account_ref.trim();
    if slot_id.is_empty()
        || slot_id.contains('/')
        || slot_id.contains('\\')
        || slot_id.contains("..")
    {
        return None;
    }
    let install_path = project_root
        .join("vms")
        .join(slot_id)
        .join("run")
        .join("codex-installation-id");
    let profile_path = project_root
        .join("data")
        .join("computers")
        .join(slot_id)
        .join("computer-profile.json");
    let vm_path = project_root.join("vms").join(format!("{slot_id}.json"));
    let fingerprint = IdentityFilesFingerprint {
        installation_id: file_stamp(&install_path),
        profile: file_stamp(&profile_path),
        vm_record: file_stamp(&vm_path),
    };
    let cache_key = (project_root.to_path_buf(), CompactString::from(slot_id));
    if let Some(hit) = CODEX_IDENTITY_CACHE.get(&cache_key)
        && hit.fingerprint == fingerprint
    {
        return hit.identity.clone();
    }

    let resolved = resolve_codex_slot_identity_uncached(
        project_root,
        slot_id,
        &profile_path,
    );
    if CODEX_IDENTITY_CACHE.len() < MAX_CODEX_IDENTITY_CACHE_ENTRIES
        || CODEX_IDENTITY_CACHE.contains_key(&cache_key)
    {
        CODEX_IDENTITY_CACHE.insert(
            cache_key,
            CachedCodexSlotIdentity {
                fingerprint,
                identity: resolved.clone(),
            },
        );
    }
    resolved
}

fn resolve_codex_slot_identity_uncached(
    project_root: &Path,
    slot_id: &str,
    profile_path: &Path,
) -> Option<ResolvedCodexSlotIdentity> {
    let existing_id = read_slot_installation_id_file(project_root, slot_id);
    if let Ok(raw) = std::fs::read_to_string(profile_path) {
        if let Ok(profile) = serde_json::from_str::<serde_json::Value>(&raw) {
            if let Some(mut resolved) =
                derive_identity_from_computer_profile(&profile, existing_id.as_deref())
            {
                if resolved.device_id.is_none() {
                    resolved.device_id = read_vm_record_json(project_root, slot_id)
                        .as_ref()
                        .and_then(vm_installation_id);
                }
                return Some(resolved);
            }
        }
    }

    // Legacy Docker/KVM fallback: no unified computer-profile.json, check vm.json guest runtime + installation_id.
    let vm = read_vm_record_json(project_root, slot_id);
    let telemetry_runtime = vm.as_ref().and_then(|v| {
        let rt = v.get("runtime")?.as_object()?;
        let collected = rt.get("identity_collected_at")?;
        if collected.is_null()
            || collected == &serde_json::Value::Bool(false)
            || collected.as_str() == Some("")
        {
            return None;
        }
        let os = rt
            .get("guest_platform")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let ver = rt
            .get("guest_os_version")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        let arch = rt
            .get("guest_arch")
            .and_then(|x| x.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        Some(serde_json::json!({
            "runtime_os": os,
            "runtime_os_version": ver,
            "runtime_arch": arch,
        }))
    });
    let device_id = existing_id.or_else(|| vm.as_ref().and_then(vm_installation_id));
    if device_id.is_none() && telemetry_runtime.is_none() {
        return None;
    }
    Some(ResolvedCodexSlotIdentity {
        device_id,
        client_environment: None,
        telemetry_runtime,
    })
}

/// Inject missing `options.{client_environment, telemetry_runtime}` into `envelope` without
/// overwriting caller-supplied fields or creating an empty `options` block. `installation_id`
/// is always pinned to the slot's registered `device_id` when one is known.
pub fn inject_codex_identity_options(
    envelope: &mut CodexKernelEnvelope,
    identity: &ResolvedCodexSlotIdentity,
) {
    let mut opts = envelope.options.clone().unwrap_or_default();
    if opts.client_environment.is_none() {
        opts.client_environment = identity.client_environment.clone();
    }
    if opts.telemetry_runtime.is_none() {
        opts.telemetry_runtime = identity.telemetry_runtime.clone();
    }
    // The slot's registered `device_id` is authoritative: the shared kernel rejects any other
    // `installation_id` for this account with 409 `AccountIdentityMismatch`, so a gateway-synthesized
    // id (e.g. `ensure_uuid_v4_installation_id` seeded from the slot id) must not win over it.
    if let Some(registered) = identity.device_id.as_ref() {
        opts.installation_id = Some(registered.clone());
        if opts.client_features == Some(true) {
            inject_codex_client_metadata(
                &mut envelope.body,
                &mut envelope.headers,
                registered,
                DEFAULT_CODEX_ORIGINATOR,
                envelope.session.session_id.as_deref(),
                envelope.request_id.as_deref(),
                true,
            );
        }
    }
    if !opts.is_empty() {
        envelope.options = Some(opts);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slot_identity_cache_hits_and_invalidates_on_atomic_replace() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "vm2api-slot-id-cache-{}-{nanos}",
            std::process::id()
        ));
        let slot = "codex-cache-test";
        let install_dir = root.join("vms").join(slot).join("run");
        let profile_dir = root.join("data").join("computers").join(slot);
        std::fs::create_dir_all(&install_dir).unwrap();
        std::fs::create_dir_all(&profile_dir).unwrap();

        let id1 = "11111111-1111-4111-8111-111111111111";
        let id2 = "22222222-2222-4222-8222-222222222222";
        let install_path = install_dir.join("codex-installation-id");
        let profile_path = profile_dir.join("computer-profile.json");
        std::fs::write(&install_path, id1).unwrap();
        std::fs::write(
            &profile_path,
            r#"{"device":{"os_release":{"id":"ubuntu","version_id":"24.04"},"arch":"x86_64"}}"#,
        )
        .unwrap();

        let first = resolve_codex_slot_identity(&root, slot).unwrap();
        assert_eq!(first.device_id.as_deref(), Some(id1));
        let second = resolve_codex_slot_identity(&root, slot).unwrap();
        assert_eq!(second, first);

        // Atomic replace changes inode and must invalidate cached identity immediately.
        let tmp_install = install_dir.join("codex-installation-id.tmp");
        std::fs::write(&tmp_install, id2).unwrap();
        std::fs::rename(&tmp_install, &install_path).unwrap();

        let refreshed = resolve_codex_slot_identity(&root, slot).unwrap();
        assert_eq!(refreshed.device_id.as_deref(), Some(id2));

        let _ = std::fs::remove_dir_all(&root);
    }
}
