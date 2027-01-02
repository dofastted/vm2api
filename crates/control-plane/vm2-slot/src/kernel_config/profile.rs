use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};

use super::*;

pub fn ensure_host_private_dir(
    dir: &str,
    owner: FileOwner,
    privilege: Privilege,
) -> std::io::Result<()> {
    let existing = match fs::symlink_metadata(dir) {
        Ok(m) => Some(m),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let existing = match existing {
        Some(m) if m.file_type().is_symlink() || !m.is_dir() => {
            fs::remove_file(dir)?;
            None
        }
        other => other,
    };
    if existing.is_none() {
        fs::DirBuilder::new().mode(0o700).create(dir)?;
    }
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
    if privilege.root {
        let (u, g) = owner.chown_ids();
        std::os::unix::fs::chown(dir, u, g)?;
    }
    Ok(())
}

fn is_hex_device_id(v: Option<&JsValue>) -> bool {
    let s = js_trim(&str_nullish(v.filter(|v| v.truthy()))).to_string();
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub fn sync_slot_claude_profile_json(
    home_dir: &str,
    vm: &JsValue,
    work_dir: &str,
    container_home: &str,
    owner: FileOwner,
    privilege: Privilege,
    clock: &dyn Clock,
) -> std::io::Result<bool> {
    if home_dir.is_empty() {
        return Ok(false);
    }
    // Refuse symlinked homes or .claude directories.
    for p in [home_dir.to_string(), jspath::join(&[home_dir, ".claude"])] {
        if let Ok(m) = fs::symlink_metadata(&p) {
            if m.file_type().is_symlink() || !m.is_dir() {
                return Err(std::io::Error::other("unsafe_credential_path"));
            }
        }
    }
    let config_dir = jspath::join(&[home_dir, ".claude"]);
    let created = !Path::new(home_dir).exists();
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(home_dir)?;
    let (u, g) = owner.chown_ids();
    if created && privilege.root {
        let _ = std::os::unix::fs::chown(home_dir, u, g);
    }
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&config_dir)?;
    if privilege.root {
        let _ = std::os::unix::fs::chown(&config_dir, u, g);
    }
    let mp = plain_object(vm.get("machine_profile"));
    let mp_dev = mp.and_then(|m| m.get("device_id"));
    let fp_dev = get(vm.get("fingerprint"), "device_id");
    let device_id = if is_hex_device_id(mp_dev) {
        mp_dev.map(JsValue::to_js_string).unwrap_or_default()
    } else if is_hex_device_id(fp_dev) && mp.is_some() {
        fp_dev.map(JsValue::to_js_string).unwrap_or_default()
    } else {
        String::new()
    };
    let mp_mid = mp.and_then(|m| m.get("machine_id"));
    let machine_id = if is_hex_device_id(mp_mid) {
        mp_mid.map(JsValue::to_js_string).unwrap_or_default()
    } else {
        device_id.clone()
    };
    let str_of = |v: Option<&JsValue>| {
        js_trim(
            &v.filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_default(),
        )
        .to_string()
    };
    let account = {
        let a = str_of(get(vm.get("claude"), "account_uuid"));
        if a.is_empty() {
            str_of(vm.get("account_uuid"))
        } else {
            a
        }
    };
    let org = {
        let o = str_of(get(vm.get("claude"), "org_uuid"));
        if o.is_empty() {
            str_of(vm.get("org_uuid"))
        } else {
            o
        }
    };
    let mut wrote = false;
    for file in [
        jspath::join(&[&config_dir, ".claude.json"]),
        jspath::join(&[home_dir, ".claude.json"]),
    ] {
        let mut doc = JsObject::new();
        let mut mode = 0o600;
        let mut ids = if privilege.root { (u, g) } else { (None, None) };
        let mut existed = false;
        match fs::symlink_metadata(&file) {
            Ok(st) => {
                if st.file_type().is_symlink() || !st.is_file() {
                    continue;
                }
                existed = true;
                mode = st.mode() & 0o777;
                ids = (Some(st.uid()), Some(st.gid()));
                match fs::read_to_string(&file)
                    .ok()
                    .and_then(|t| jsjson::parse(&t).ok())
                {
                    Some(JsValue::Object(o)) => doc = o,
                    _ => continue,
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => continue,
        }
        let mut changed = !existed;
        if !is_true(doc.get("hasCompletedOnboarding")) {
            doc.set("hasCompletedOnboarding", true);
            changed = true;
        }
        if !matches!(doc.get("theme"), Some(JsValue::String(s)) if !s.is_empty()) {
            doc.set("theme", "dark");
            changed = true;
        }
        if !device_id.is_empty()
            && doc.get("userID").and_then(JsValue::as_str) != Some(device_id.as_str())
        {
            doc.set("userID", device_id.clone());
            changed = true;
        }
        if !machine_id.is_empty()
            && doc.get("machineID").and_then(JsValue::as_str) != Some(machine_id.as_str())
        {
            doc.set("machineID", machine_id.clone());
            changed = true;
        }
        if !account.is_empty() {
            let prev = plain_object(doc.get("oauthAccount"))
                .cloned()
                .unwrap_or_default();
            let mut next = JsObject::new();
            next.set("accountUuid", account.clone());
            if !org.is_empty() {
                next.set("organizationUuid", org.clone());
            }
            let prev_org = prev
                .get("organizationUuid")
                .filter(|v| v.truthy())
                .map(JsValue::to_js_string)
                .unwrap_or_default();
            if prev.get("accountUuid").and_then(JsValue::as_str) != Some(account.as_str())
                || org != prev_org
                || prev.contains_key("emailAddress")
                || prev.contains_key("email")
            {
                doc.set("oauthAccount", next);
                changed = true;
            }
        }
        for k in ["email", "emailAddress", "email_address"] {
            if doc.remove(k).is_some() {
                changed = true;
            }
        }
        if plain_object(doc.get("projects")).is_none() {
            doc.set("projects", JsObject::new());
            changed = true;
        }
        for folder in [work_dir, container_home]
            .into_iter()
            .filter(|f| !f.is_empty())
        {
            let mut projects = plain_object(doc.get("projects"))
                .cloned()
                .unwrap_or_default();
            let mut project = plain_object(projects.get(folder))
                .cloned()
                .unwrap_or_default();
            if is_true(project.get("hasTrustDialogAccepted")) {
                continue;
            }
            project.set("hasTrustDialogAccepted", true);
            projects.set(folder, project);
            doc.set("projects", projects);
            changed = true;
        }
        if !changed {
            continue;
        }
        let tmp = format!("{file}.{}.{}.tmp", std::process::id(), clock.now_ms());
        let body = format!("{}\n", jsjson::stringify(&JsValue::Object(doc)));
        {
            let mut f = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(mode)
                .open(&tmp)?;
            f.write_all(body.as_bytes())?;
        }
        if ids.0.is_some() || ids.1.is_some() {
            let _ = std::os::unix::fs::chown(&tmp, ids.0, ids.1);
        }
        fs::rename(&tmp, &file)?;
        wrote = true;
    }
    Ok(wrote)
}

pub fn ensure_slot_claude_ownership(home_dir: &str, uid: u32, gid: u32) -> std::io::Result<()> {
    for p in [home_dir.to_string(), jspath::join(&[home_dir, ".claude"])] {
        if let Ok(m) = fs::symlink_metadata(&p) {
            if m.file_type().is_symlink() || !m.is_dir() {
                return Err(std::io::Error::other("unsafe_credential_path"));
            }
        }
    }
    let claude_dir = jspath::join(&[home_dir, ".claude"]);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&claude_dir)?;
    let mut paths = vec![home_dir.to_string(), claude_dir.clone()];
    for name in [
        "credentials.json",
        "credentials.json.lock",
        ".credentials.json",
    ] {
        paths.push(jspath::join(&[&claude_dir, name]));
    }
    for p in paths {
        match fs::symlink_metadata(&p) {
            Ok(m) if m.file_type().is_symlink() => {
                let _ = std::os::unix::fs::lchown(&p, Some(uid), Some(gid));
            }
            Ok(_) => {
                let _ = std::os::unix::fs::chown(&p, Some(uid), Some(gid));
            }
            Err(_) => {}
        }
    }
    Ok(())
}
