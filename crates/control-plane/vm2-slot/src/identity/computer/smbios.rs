use std::fs;
use std::path::Path;

use crate::jscompat_local::json::{self as jsjson, JsValue, js_trim};
use crate::jscompat_local::path as jspath;
use crate::machine_spec::MachineRandom;
use crate::vm_file::write_atomic_text;

use super::js_str;

pub fn is_rfc4122_uuid(value: &str) -> bool {
    let s = js_trim(value);
    if s.is_empty() || s == "-" {
        return false;
    }
    let b = s.as_bytes();
    b.len() == 36
        && b.iter().enumerate().all(|(i, c)| match i {
            8 | 13 | 18 | 23 => *c == b'-',
            _ => c.is_ascii_hexdigit(),
        })
}

pub fn coerce_rfc4122_uuid(value: &str, r: &dyn MachineRandom) -> String {
    let s = js_trim(value);
    if is_rfc4122_uuid(s) {
        s.to_lowercase()
    } else {
        r.uuid()
    }
}

fn split_smbios(body: &str) -> Vec<String> {
    let chars: Vec<char> = body.chars().collect();
    let mut parts = Vec::new();
    let mut cur = String::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == ',' && chars.get(i + 1) == Some(&',') {
            cur.push(',');
            i += 2;
            continue;
        }
        if chars[i] == ',' {
            parts.push(std::mem::take(&mut cur));
            i += 1;
            continue;
        }
        cur.push(chars[i]);
        i += 1;
    }
    parts.push(cur);
    parts
}

fn coalesce_broken_comma_parts(parts: Vec<String>) -> Vec<String> {
    let mut merged: Vec<String> = Vec::new();
    for p in parts {
        if !p.contains('=') && !merged.is_empty() {
            let last = merged.last_mut().expect("non-empty");
            last.push(',');
            last.push_str(&p);
        } else {
            merged.push(p);
        }
    }
    merged
}

fn join_smbios(parts: &[String]) -> String {
    parts
        .iter()
        .map(|p| p.replace(',', ",,"))
        .collect::<Vec<_>>()
        .join(",")
}

fn t(s: &str) -> &str {
    js_trim(s)
}

fn split_lines(text: &str) -> Vec<&str> {
    text.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

fn uuid_from_qemu_smbios_args(text: &str) -> String {
    let lines: Vec<&str> = split_lines(text)
        .into_iter()
        .map(t)
        .filter(|l| !l.is_empty())
        .collect();
    let mut uuid = String::new();
    let mut type1 = String::new();
    let mut i = 0;
    while i < lines.len() {
        if lines[i] == "-uuid" && lines.get(i + 1).is_some_and(|n| !n.starts_with('-')) {
            i += 1;
            uuid = lines[i].to_string();
        } else if lines[i] == "-smbios"
            && lines.get(i + 1).is_some_and(|n| n.starts_with("type=1,"))
        {
            i += 1;
            type1 = lines[i].to_string();
        }
        i += 1;
    }
    let mut field_uuid: Option<String> = None;
    for part in split_smbios(&type1) {
        if let Some(eq) = part.find('=').filter(|e| *e > 0) {
            if &part[..eq] == "uuid" {
                field_uuid = Some(part[eq + 1..].to_string());
            }
        }
    }
    let pick = field_uuid.filter(|s| !s.is_empty()).unwrap_or(uuid);
    t(&pick).to_string()
}

fn set_type1_uuid(type1: &str, uuid: &str) -> String {
    let body = type1.strip_prefix("type=1,").unwrap_or(type1);
    let parts = if body.is_empty() {
        Vec::new()
    } else {
        coalesce_broken_comma_parts(split_smbios(body))
    };
    let mut found = false;
    let mut next: Vec<String> = parts
        .into_iter()
        .map(|p| match p.find('=') {
            Some(eq) if eq > 0 && &p[..eq] == "uuid" => {
                found = true;
                format!("uuid={uuid}")
            }
            _ => p,
        })
        .collect();
    if !found {
        next.push(format!("uuid={uuid}"));
    }
    format!("type=1,{}", join_smbios(&next))
}

pub fn patch_qemu_smbios_args_uuid(text: &str, uuid: &str) -> String {
    let lines = split_lines(text);
    let mut out: Vec<String> = Vec::new();
    let mut has_uuid_flag = false;
    let mut type1_patched = false;
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = t(line);
        if trimmed == "-uuid" {
            has_uuid_flag = true;
            out.push(line.to_string());
            if lines.get(i + 1).is_some_and(|n| !t(n).starts_with('-')) {
                i += 1;
            }
            out.push(uuid.to_string());
            i += 1;
            continue;
        }
        if trimmed == "-smbios" {
            out.push(line.to_string());
            if let Some(n) = lines.get(i + 1).filter(|n| t(n).starts_with("type=1,")) {
                out.push(set_type1_uuid(t(n), uuid));
                type1_patched = true;
                i += 1;
            }
            i += 1;
            continue;
        }
        out.push(line.to_string());
        i += 1;
    }
    let mut joined = out.join("\n");
    if !has_uuid_flag {
        let body = joined
            .trim_end_matches(jsjson::is_js_whitespace)
            .to_string();
        joined = if body.is_empty() {
            format!("-uuid\n{uuid}\n")
        } else {
            format!("-uuid\n{uuid}\n{body}\n")
        };
    } else if !type1_patched {
        let body = joined
            .trim_end_matches(jsjson::is_js_whitespace)
            .to_string();
        joined = format!("{body}\n-smbios\n{}\n", set_type1_uuid("type=1,", uuid));
    }
    if !joined.ends_with('\n') {
        joined.push('\n');
    }
    joined
}

pub fn repair_kvm_fingerprint_uuid(dir: &str, r: &dyn MachineRandom) -> bool {
    let ident = jspath::join(&[dir, "identity.json"]);
    let smbios = jspath::join(&[dir, "qemu-smbios.args"]);
    if !Path::new(&ident).exists() || !Path::new(&smbios).exists() {
        return false;
    }
    let Some(mut data) = fs::read_to_string(&ident)
        .ok()
        .and_then(|t| jsjson::parse(&t).ok())
        .and_then(|v| match v {
            JsValue::Object(o) => Some(o),
            _ => None,
        })
    else {
        return false;
    };
    let Ok(args) = fs::read_to_string(&smbios) else {
        return false;
    };
    let from_args = uuid_from_qemu_smbios_args(&args);
    let cur = js_str(data.get("uuid"));
    let src = if !cur.is_empty() {
        cur.clone()
    } else {
        from_args
    };
    let uuid = coerce_rfc4122_uuid(&src, r);
    let mut changed = false;
    if !is_rfc4122_uuid(js_trim(&cur)) {
        data.set("uuid", uuid.as_str());
        if let Some(JsValue::Object(hw)) = data.get_mut("hardware") {
            if !is_rfc4122_uuid(js_trim(&js_str(hw.get("hardware_uuid")))) {
                hw.set("hardware_uuid", uuid.as_str());
            }
        }
        let _ = write_atomic_text(
            &ident,
            &jsjson::stringify_pretty(&JsValue::Object(data)),
            Some(0o600),
        );
        changed = true;
    }
    let args = fs::read_to_string(&smbios).unwrap_or(args);
    let patched = patch_qemu_smbios_args_uuid(&args, &uuid);
    if patched != args && fs::write(&smbios, patched).is_ok() {
        changed = true;
    }
    changed
}
