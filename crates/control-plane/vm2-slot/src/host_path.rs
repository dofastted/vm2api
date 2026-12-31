use crate::jscompat_local::json::{self as jsjson, JsValue};
use crate::jscompat_local::path as jspath;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountEntry {
    pub destination: String,
    pub source: String,
}

pub fn parse_mounts(raw: &str, cwd: &str) -> Vec<MountEntry> {
    let Ok(JsValue::Array(items)) = jsjson::parse(raw) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|m| {
            let d = jsjson::js_trim(&crate::kind::str_or_empty(m.get("Destination"))).to_string();
            let s = jsjson::js_trim(&crate::kind::str_or_empty(m.get("Source"))).to_string();
            (d.starts_with('/') && s.starts_with('/')).then(|| MountEntry {
                destination: jspath::resolve(cwd, &[&d]),
                source: jspath::resolve(cwd, &[&s]),
            })
        })
        .collect()
}

fn is_inside(child: &str, parent: &str) -> bool {
    if child == parent {
        return true;
    }
    let p = if parent.ends_with('/') {
        parent.to_string()
    } else {
        format!("{parent}/")
    };
    child.starts_with(&p)
}

pub fn build_host_map(
    project_root: &str,
    host_root: &str,
    mounts: &[MountEntry],
    cwd: &str,
) -> Vec<MountEntry> {
    let root = if project_root.is_empty() {
        String::new()
    } else {
        jspath::resolve(cwd, &[project_root])
    };
    let mut entries = Vec::new();
    if !root.is_empty() && !host_root.is_empty() {
        entries.push(MountEntry {
            destination: root.clone(),
            source: jspath::resolve(cwd, &[host_root]),
        });
    }
    for m in mounts {
        if !root.is_empty() && !is_inside(&m.destination, &root) {
            continue;
        }
        entries.push(m.clone());
    }
    // Stable sort preserves insertion order among equal-length mount prefixes.
    entries.sort_by_key(|e| std::cmp::Reverse(e.destination.len()));
    entries
}

pub fn map_host_path(p: &str, entries: &[MountEntry], cwd: &str) -> String {
    if p.is_empty() {
        return String::new();
    }
    let abs = jspath::resolve(cwd, &[p]);
    for e in entries {
        if abs == e.destination {
            return e.source.clone();
        }
        if is_inside(&abs, &e.destination) {
            return jspath::join(&[&e.source, &jspath::relative(cwd, &e.destination, &abs)]);
        }
    }
    abs
}
