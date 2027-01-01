use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use regex::Regex;
use serde_json::{Map, Value, json};
use sha2::{Digest as _, Sha256};

use crate::env::SlotEnv;

use super::database::{arch_weights_cover, arch_weights_ok};
use super::hardware::{
    bundled_product_versions, check_mac_version, field_error, pool_has_release_for,
};
use super::schema::{MAC_VERSION, rebuild_obj};
use super::{
    ComputerSource, DbReport, Dropped, MAX_APPLE_OUIS, MAX_MACOS_VERSIONS, MAX_PAYLOAD_BYTES,
    MAX_PROFILES_PER_DB, MAX_SHARED_DB_ENTRIES, MAX_SHARED_SPECS, SourceRequest, SpecBody,
    SpecError, effective_min_macos, inspect, normalize_oui, parse_database_input,
    sanitize_database_with_os, sanitize_spec_input, spec_kin_file,
};

mod pinned;

pub use pinned::{
    ComputerInput, PackagedSource, export_slot_source, parse_packaged_source,
    record_computer_source, slot_computer_input,
};

static SPEC_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^cs_[0-9a-f]{16}$").expect("static regex"));
static ENTRY_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^ce_[0-9a-f]{16}$").expect("static regex"));
static VM_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z0-9_-]{1,64}$").expect("static regex"));

pub const SHARED_DB_ID: &str = "shared";
const SHARED_DB_NAME: &str = "共享真机数据库";

const PINNED_FILES: [&str; 5] = [
    "spec.json",
    "macos-corpus.json",
    "pc-corpus.json",
    "linux-corpus.json",
    "windows-corpus.json",
];

pub fn computer_specs_root(project_root: &str, env: &SlotEnv) -> PathBuf {
    let data = env.trimmed("KIN_DATA_DIR");
    let base = if data.is_empty() {
        Path::new(project_root).join("data")
    } else {
        PathBuf::from(data)
    };
    base.join("computer-specs")
}

fn sha256_hex(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

fn mkdir_0700(dir: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)
}

fn io_error(e: std::io::Error) -> SpecError {
    SpecError::new(500, "storage_failed", format!("写入失败：{}", e.kind()))
}

const MAX_STORE_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Reads a regular file without following symlinks (lstat + O_NOFOLLOW + fstat), capped at `limit` bytes.
fn read_regular(path: &Path, limit: u64) -> std::io::Result<Vec<u8>> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let refuse =
        |what: &str| std::io::Error::new(std::io::ErrorKind::InvalidData, what.to_string());
    if !fs::symlink_metadata(path)?.file_type().is_file() {
        return Err(refuse("not a regular file"));
    }
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = f.metadata()?;
    if !meta.is_file() {
        return Err(refuse("not a regular file"));
    }
    if meta.len() > limit {
        return Err(refuse("file too large"));
    }
    let mut out = Vec::with_capacity(meta.len() as usize);
    f.take(limit + 1).read_to_end(&mut out)?;
    if out.len() as u64 > limit {
        return Err(refuse("file too large"));
    }
    Ok(out)
}

fn storage_corrupt() -> SpecError {
    SpecError::new(
        500,
        "storage_corrupt",
        "共享规格 / 真机库文件已损坏，未做任何修改。请管理员检查数据目录。",
    )
}

fn database_shape_ok(doc: &Value) -> bool {
    let Some(o) = doc.as_object() else {
        return false;
    };
    if !o.contains_key("macos")
        && !o.contains_key("pc")
        && !o.contains_key("linux")
        && !o.contains_key("windows")
    {
        return false;
    }
    let counts_ok = o.get("stripped_fields").is_none_or(|v| {
        v.as_object()
            .is_some_and(|m| m.values().all(|n| n.as_u64().is_some()))
    });
    let sections_ok = ["macos", "pc", "linux", "windows"]
        .iter()
        .all(|k| match o.get(*k) {
            None => true,
            Some(Value::Object(sec)) => match sec.get("entries") {
                None => true,
                Some(Value::Array(items)) => items.iter().all(|e| {
                    e.get("id").is_some_and(Value::is_string)
                        && e.get("profile").is_some_and(Value::is_object)
                }),
                Some(_) => false,
            },
            Some(_) => false,
        });
    let mac = o.get("macos").and_then(Value::as_object);
    let extra_ok = |k: &str, ok: &dyn Fn(&Value) -> bool| mac.and_then(|m| m.get(k)).is_none_or(ok);
    // Validate extras strictly as corruption; otherwise replace/append would silently overwrite damaged data.
    counts_ok
        && sections_ok
        && extra_ok("macos_versions", &stored_macos_versions_ok)
        && extra_ok("apple_ouis", &|v| {
            v.as_array().is_some_and(|a| {
                (1..=MAX_APPLE_OUIS).contains(&a.len())
                    && a.iter()
                        .all(|x| x.as_str().and_then(normalize_oui).is_some())
            })
        })
        && extra_ok("arch_weights", &|v| {
            v.as_object()
                .is_some_and(|m| m.keys().all(|k| matches!(k.as_str(), "arm64" | "x64")))
                && arch_weights_ok(v, &mut Dropped::default()).is_ok()
        })
}

fn stored_macos_versions_ok(v: &Value) -> bool {
    let Some(items) = v.as_array() else {
        return false;
    };
    (1..=MAX_MACOS_VERSIONS).contains(&items.len())
        && items.iter().enumerate().all(|(i, x)| {
            let path = format!("macos_versions[{i}]");
            x.as_object()
                .and_then(|o| rebuild_obj(MAC_VERSION, o, &path, &mut Dropped::default()).ok())
                .is_some_and(|o| check_mac_version(&o, &path).is_ok())
        })
}

fn spec_shape_ok(doc: &Value) -> bool {
    ["id", "name", "os"]
        .iter()
        .all(|k| doc.get(*k).is_some_and(Value::is_string))
        && doc.get("hardware").is_some_and(Value::is_object)
        && doc
            .get("preset")
            .is_none_or(|p| p.is_object() || p.is_null())
}

/// Returns Ok(None) only when missing; corrupt/unreadable JSON must error and never be overwritten as empty.
fn read_doc(path: &Path) -> Result<Option<Value>, SpecError> {
    let bytes = match read_regular(path, MAX_STORE_FILE_BYTES) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(SpecError::new(
                500,
                "storage_failed",
                format!("读取失败：{}", e.kind()),
            ));
        }
    };
    match serde_json::from_slice::<Value>(&bytes) {
        Ok(v @ Value::Object(_)) => Ok(Some(v)),
        _ => Err(SpecError::new(
            500,
            "storage_corrupt",
            "共享规格 / 真机库文件已损坏，未做任何修改。请管理员检查数据目录。",
        )),
    }
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;
    let dir = path.parent().unwrap_or(Path::new("."));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let tmp = dir.join(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        crate::util::random_hex(6)?
    ));
    let res = (|| {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if let Err(e) = res {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    if let Ok(d) = fs::File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

fn canonical(v: &Value) -> String {
    match v {
        Value::Object(m) => {
            let sorted: BTreeMap<&String, String> =
                m.iter().map(|(k, x)| (k, canonical(x))).collect();
            let parts: Vec<String> = sorted
                .into_iter()
                .map(|(k, x)| format!("{}:{x}", Value::String(k.clone())))
                .collect();
            format!("{{{}}}", parts.join(","))
        }
        Value::Array(a) => format!(
            "[{}]",
            a.iter().map(canonical).collect::<Vec<_>>().join(",")
        ),
        other => other.to_string(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImportMode {
    Append,
    Replace,
}

impl ImportMode {
    pub fn parse(v: Option<&Value>) -> Result<Self, SpecError> {
        match v.and_then(Value::as_str).map(str::trim) {
            None | Some("") | Some("append") | Some("merge") => Ok(Self::Append),
            Some("replace") => Ok(Self::Replace),
            _ => Err(field_error("mode", "mode 应为 append 或 replace")),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Append => "append",
            Self::Replace => "replace",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ImportOutcome {
    pub mode: ImportMode,
    pub added: usize,
    pub duplicates: usize,
    pub replaced: usize,
    pub report: DbReport,
}

impl ImportOutcome {
    pub fn to_json(&self) -> Value {
        let mut v = self.report.to_json();
        v["mode"] = json!(self.mode.as_str());
        v["added"] = json!(self.added);
        v["duplicates"] = json!(self.duplicates);
        v["replaced"] = json!(self.replaced);
        v
    }
}

fn entries_of<'a>(db: &'a Value, kind: &str) -> &'a [Value] {
    let slice = |k: &str| {
        db.get(k)
            .and_then(|sec| sec.get("entries"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
    };
    match kind {
        "linux" | "pc" => {
            if let Some(lx) = slice("linux") {
                if !lx.is_empty() || slice("pc").is_none() {
                    return lx;
                }
            }
            slice("pc").unwrap_or(&[])
        }
        other => slice(other).unwrap_or(&[]),
    }
}

fn normalize_loaded_database(mut doc: Value) -> Value {
    if let Some(o) = doc.as_object_mut() {
        let has_linux = o
            .get("linux")
            .and_then(|v| v.get("entries"))
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty());
        if !has_linux {
            if let Some(pc) = o.get("pc").cloned() {
                if pc
                    .get("entries")
                    .and_then(Value::as_array)
                    .is_some_and(|a| !a.is_empty())
                {
                    o.insert("linux".into(), pc);
                }
            }
        }
        for k in ["linux", "windows", "macos"] {
            if !o.contains_key(k) {
                o.insert(k.into(), json!({ "entries": [] }));
            }
        }
    }
    doc
}

fn entry_label(kind: &str, p: &Value) -> String {
    let s = |v: Option<&Value>| v.and_then(Value::as_str).unwrap_or("").to_string();
    let parts = if kind == "macos" {
        vec![
            s(p.get("marketing_name")),
            s(p.get("model_identifier")),
            s(p.get("chip_brand")),
        ]
    } else {
        let sys = p.get("system");
        vec![
            s(sys.and_then(|x| x.get("Manufacturer"))),
            s(sys.and_then(|x| x.get("Product Name"))),
            s(p.get("processor").and_then(|x| x.get("Version"))),
        ]
    };
    parts
        .into_iter()
        .filter(|x| !x.is_empty())
        .collect::<Vec<_>>()
        .join(" · ")
}

pub struct ComputerSpecStore {
    root: PathBuf,
    write_lock: Mutex<()>,
}

impl ComputerSpecStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            write_lock: Mutex::new(()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    fn specs_dir(&self) -> PathBuf {
        self.root.join("specs")
    }

    fn db_path(&self) -> PathBuf {
        self.root.join("database.json")
    }

    fn ensure_dir(&self, dir: &Path) -> Result<(), SpecError> {
        self.checked_dir(dir, true)?;
        Ok(())
    }

    /// Walks from store root to `dir` rejecting any symlink component; all store I/O must go through this.
    fn checked_dir(&self, dir: &Path, create: bool) -> Result<bool, SpecError> {
        let unsafe_dir = || {
            SpecError::new(
                500,
                "storage_failed",
                "规格存储目录中有符号链接或非目录项，已拒绝访问",
            )
        };
        let rel = dir
            .strip_prefix(&self.root)
            .map_err(|_| SpecError::new(500, "storage_failed", "目录不在规格存储目录下"))?;
        let step = |cur: &Path| -> Result<bool, SpecError> {
            match fs::symlink_metadata(cur) {
                Ok(m) if m.file_type().is_dir() => Ok(true),
                Ok(_) => Err(unsafe_dir()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                    if !create {
                        return Ok(false);
                    }
                    match fs::DirBuilder::new().mode(0o700).create(cur) {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(e) => return Err(io_error(e)),
                    }
                    if fs::symlink_metadata(cur).is_ok_and(|m| m.file_type().is_dir()) {
                        Ok(true)
                    } else {
                        Err(unsafe_dir())
                    }
                }
                Err(e) => Err(io_error(e)),
            }
        };
        // Start symlink checks at store root; parent data dir may legitimately be a mount or symlink.
        if create {
            if let Some(parent) = self.root.parent().filter(|p| !p.as_os_str().is_empty()) {
                if fs::symlink_metadata(parent).is_err() {
                    mkdir_0700(parent).map_err(io_error)?;
                }
            }
        }
        if !step(&self.root)? {
            return Ok(false);
        }
        let mut cur = self.root.clone();
        for c in rel.components() {
            match c {
                std::path::Component::Normal(n) => cur.push(n),
                _ => return Err(SpecError::new(500, "storage_failed", "目录路径无效")),
            }
            if !step(&cur)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn read_store_doc(&self, path: &Path) -> Result<Option<Value>, SpecError> {
        let dir = path.parent().unwrap_or(&self.root);
        if !self.checked_dir(dir, false)? {
            return Ok(None);
        }
        read_doc(path)
    }

    fn safe_slot_dir(&self, vm_id: &str) -> Option<PathBuf> {
        let dir = self.slot_dir(vm_id)?;
        matches!(self.checked_dir(&dir, false), Ok(true)).then_some(dir)
    }

    fn write_json(&self, path: &Path, doc: &Value) -> Result<(), SpecError> {
        if let Some(dir) = path.parent() {
            self.ensure_dir(dir)?;
        }
        let text = serde_json::to_vec_pretty(doc)
            .map_err(|e| SpecError::new(500, "storage_failed", format!("序列化失败：{e}")))?;
        write_private_atomic(path, &text).map_err(io_error)
    }

    fn new_id(prefix: &str) -> Result<String, SpecError> {
        Ok(format!(
            "{prefix}_{}",
            crate::util::random_hex(8).map_err(io_error)?
        ))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, ()> {
        self.write_lock.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn list_specs(&self) -> Result<Vec<Value>, SpecError> {
        if !self.checked_dir(&self.specs_dir(), false)? {
            return Ok(Vec::new());
        }
        let rd = fs::read_dir(self.specs_dir()).map_err(io_error)?;
        let mut out: Vec<Value> = Vec::new();
        for e in rd {
            let e = e.map_err(io_error)?;
            let Ok(name) = e.file_name().into_string() else {
                continue;
            };
            let Some(id) = name.strip_suffix(".json").filter(|id| SPEC_ID.is_match(id)) else {
                continue;
            };
            match self.read_store_doc(&self.specs_dir().join(format!("{id}.json")))? {
                Some(doc) if spec_shape_ok(&doc) => out.push(doc),
                Some(_) => return Err(storage_corrupt()),
                None => {}
            }
        }
        let key = |v: &Value| {
            (
                v.get("created_at")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                v.get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            )
        };
        out.sort_by_key(key);
        Ok(out)
    }

    pub fn get_spec(&self, id: &str) -> Result<Option<Value>, SpecError> {
        if !SPEC_ID.is_match(id) {
            return Ok(None);
        }
        match self.read_store_doc(&self.specs_dir().join(format!("{id}.json")))? {
            Some(doc) if !spec_shape_ok(&doc) => Err(storage_corrupt()),
            other => Ok(other),
        }
    }

    fn spec_doc(
        id: &str,
        b: &SpecBody,
        created: (&str, Option<&str>),
        now: &str,
        actor: Option<&str>,
    ) -> Value {
        let mut doc = json!({
            "id": id,
            "name": b.name,
            "os": b.os,
            "hardware": Value::Object(b.hardware.clone()),
            "preset": Value::Object(b.preset.clone()),
            "created_at": created.0,
            "created_by": created.1,
            "updated_at": now,
            "updated_by": actor,
        });
        if let Some(o) = &b.mac_oui {
            doc["mac_oui"] = json!(o);
        }
        doc
    }

    pub fn create_spec(
        &self,
        actor: Option<&str>,
        body: &Value,
        now: &str,
    ) -> Result<(Value, Dropped), SpecError> {
        let b = sanitize_spec_input(body)?;
        let _g = self.lock();
        if self.list_specs()?.len() >= MAX_SHARED_SPECS {
            return Err(SpecError::new(
                409,
                "limit_reached",
                format!("自定义规格最多 {MAX_SHARED_SPECS} 条（全员共享）"),
            ));
        }
        let id = Self::new_id("cs")?;
        let doc = Self::spec_doc(&id, &b, (now, actor), now, actor);
        self.write_json(&self.specs_dir().join(format!("{id}.json")), &doc)?;
        Ok((doc, b.dropped))
    }

    pub fn update_spec(
        &self,
        actor: Option<&str>,
        id: &str,
        body: &Value,
        now: &str,
    ) -> Result<(Value, Dropped), SpecError> {
        let b = sanitize_spec_input(body)?;
        let _g = self.lock();
        let cur = self.get_spec(id)?.ok_or_else(SpecError::not_found)?;
        let created = cur
            .get("created_at")
            .and_then(Value::as_str)
            .unwrap_or(now)
            .to_string();
        let created_by = cur
            .get("created_by")
            .and_then(Value::as_str)
            .map(str::to_string);
        let doc = Self::spec_doc(id, &b, (&created, created_by.as_deref()), now, actor);
        self.write_json(&self.specs_dir().join(format!("{id}.json")), &doc)?;
        Ok((doc, b.dropped))
    }

    pub fn delete_spec(&self, id: &str) -> Result<(), SpecError> {
        let _g = self.lock();
        if self.get_spec(id)?.is_none() {
            return Err(SpecError::not_found());
        }
        fs::remove_file(self.specs_dir().join(format!("{id}.json"))).map_err(io_error)
    }

    pub fn database(&self) -> Result<Value, SpecError> {
        if let Some(doc) = self.read_store_doc(&self.db_path())? {
            return if database_shape_ok(&doc) {
                Ok(normalize_loaded_database(doc))
            } else {
                Err(storage_corrupt())
            };
        }
        Ok(json!({
            "schema_version": 2,
            "id": SHARED_DB_ID,
            "name": SHARED_DB_NAME,
            "linux": { "entries": [] },
            "windows": { "entries": [] },
            "macos": { "entries": [] },
            "stripped_fields": {},
            "updated_at": null,
            "updated_by": null,
        }))
    }

    pub fn database_summary(&self) -> Result<Value, SpecError> {
        let db = self.database()?;
        let mut items = Vec::new();
        for kind in ["linux", "windows", "macos"] {
            for e in entries_of(&db, kind) {
                let p = e.get("profile").cloned().unwrap_or(Value::Null);
                items.push(json!({
                    "id": e.get("id").cloned().unwrap_or(Value::Null),
                    "kind": kind,
                    "label": entry_label(kind, &p),
                    "added_at": e.get("added_at").cloned().unwrap_or(Value::Null),
                }));
            }
        }
        let lx = entries_of(&db, "linux").len();
        let win = entries_of(&db, "windows").len();
        let mac = entries_of(&db, "macos").len();
        let mut kinds = Vec::new();
        if lx > 0 {
            kinds.push("linux");
        }
        if win > 0 {
            kinds.push("windows");
        }
        if mac > 0 {
            kinds.push("macos");
        }
        Ok(json!({
            "id": SHARED_DB_ID,
            "name": SHARED_DB_NAME,
            "entries": lx + win + mac,
            "limit": MAX_SHARED_DB_ENTRIES,
            "kinds": kinds,
            "distribution": { "linux": lx, "windows": win, "macos": mac, "pc": lx },
            "stripped_fields": db.get("stripped_fields").cloned().unwrap_or_else(|| json!({})),
            "updated_at": db.get("updated_at").cloned().unwrap_or(Value::Null),
            "updated_by": db.get("updated_by").cloned().unwrap_or(Value::Null),
            "items": items,
        }))
    }

    fn intake(body: &Value) -> Result<(ImportMode, DbReport), SpecError> {
        // Scan the outer envelope too so tokens alongside `content` are still rejected.
        let mut envelope = body.clone();
        if let Some(o) = envelope.as_object_mut() {
            o.remove("content");
        }
        inspect(&envelope, "")?;
        let mode = ImportMode::parse(body.get("mode"))?;
        let target_os = body
            .get("os")
            .or_else(|| body.get("kind"))
            .and_then(Value::as_str);
        let content = body.get("content").cloned().unwrap_or(Value::Null);
        let parsed = parse_database_input(&content)?;
        Ok((mode, sanitize_database_with_os(&parsed, target_os)))
    }

    pub fn import_database(
        &self,
        actor: Option<&str>,
        body: &Value,
        now: &str,
    ) -> Result<ImportOutcome, SpecError> {
        let (mode, report) = Self::intake(body)?;
        if !report.valid() {
            let mut e = SpecError::new(
                400,
                "invalid_database",
                "有条目未通过校验，未保存。请先「校验并预览」修正后再导入。",
            );
            e.path = report
                .errors
                .first()
                .and_then(|x| x.get("message"))
                .and_then(Value::as_str)
                .map(str::to_string);
            return Err(e);
        }
        let _g = self.lock();
        let (mut db, out) = Self::merge_import(self.database()?, report, mode, now, actor)?;
        db["updated_at"] = json!(now);
        db["updated_by"] = json!(actor);
        self.write_json(&self.db_path(), &db)?;
        Ok(out)
    }

    pub fn preview_database(&self, body: &Value) -> Result<DbReport, SpecError> {
        let (mode, mut report) = Self::intake(body)?;
        if report.entries() > 0 {
            let db = self.database()?;
            match Self::merge_import(db, report.clone(), mode, "", None) {
                Ok(_) => {}
                Err(e) if e.status >= 500 => return Err(e),
                Err(e) => report
                    .errors
                    .push(json!({ "index": null, "message": e.message })),
            }
        }
        Ok(report)
    }

    /// Shared merge/validation path for import and preview so dry-run and real import cannot disagree.
    fn merge_import(
        mut db: Value,
        report: DbReport,
        mode: ImportMode,
        now: &str,
        actor: Option<&str>,
    ) -> Result<(Value, ImportOutcome), SpecError> {
        let incoming: [(&str, Vec<Value>); 3] = [
            (
                "macos",
                report
                    .macos_corpus
                    .as_ref()
                    .and_then(|c| c.get("profiles"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
            (
                "linux",
                report
                    .linux_corpus
                    .as_ref()
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
            (
                "windows",
                report
                    .windows_corpus
                    .as_ref()
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            ),
        ];
        let mut out = ImportOutcome {
            mode,
            added: 0,
            duplicates: 0,
            replaced: 0,
            report,
        };
        for (kind, profiles) in incoming {
            if profiles.is_empty() {
                continue;
            }
            let mut section = db[kind].as_object().cloned().unwrap_or_default();
            let mut entries: Vec<Value> = section
                .get("entries")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            if mode == ImportMode::Replace {
                out.replaced += entries.len();
                entries.clear();
                if kind == "macos" {
                    for k in ["macos_versions", "apple_ouis", "arch_weights"] {
                        section.remove(k);
                    }
                }
            }
            let mut seen: std::collections::HashSet<String> = entries
                .iter()
                .filter_map(|e| e.get("profile"))
                .map(canonical)
                .collect();
            for p in profiles {
                if !seen.insert(canonical(&p)) {
                    out.duplicates += 1;
                    continue;
                }
                entries.push(json!({
                    "id": Self::new_id("ce")?,
                    "profile": p,
                    "added_at": now,
                    "added_by": actor,
                }));
                out.added += 1;
            }
            section.insert("entries".into(), Value::Array(entries));
            if kind == "macos" {
                Self::merge_mac_extras(&mut section, out.report.macos_corpus.as_ref());
            }
            db[kind] = Value::Object(section);
        }
        if let Some(o) = db.as_object_mut() {
            o.remove("pc");
            o.insert("schema_version".into(), json!(2));
        }
        Self::check_final_database(&db)?;
        for kind in ["linux", "windows", "macos"] {
            if entries_of(&db, kind).is_empty() {
                continue;
            }
            let bytes = serde_json::to_vec(&corpus_of(&db, kind)).map_or(usize::MAX, |b| b.len());
            if bytes > MAX_PAYLOAD_BYTES {
                return Err(corpus_too_large(kind));
            }
        }
        for (kind, label) in [
            ("linux", "Linux"),
            ("windows", "Windows"),
            ("macos", "macOS"),
        ] {
            let n = entries_of(&db, kind).len();
            if n > MAX_PROFILES_PER_DB {
                return Err(SpecError::new(
                    409,
                    "limit_reached",
                    format!(
                        "共享真机数据库每种系统最多 {MAX_PROFILES_PER_DB} 条模板，导入后 {label} 将有 {n} 条；未保存。可改用「按系统替换」或先删除部分模板。"
                    ),
                ));
            }
        }
        let mut stripped: BTreeMap<String, usize> = match db.get("stripped_fields") {
            None => BTreeMap::new(),
            Some(v) => serde_json::from_value(v.clone()).map_err(|_| storage_corrupt())?,
        };
        for (k, n) in &out.report.dropped.stripped {
            *stripped.entry(k.clone()).or_default() += n;
        }
        db["stripped_fields"] = json!(stripped);
        Ok((db, out))
    }

    fn check_final_database(db: &Value) -> Result<(), SpecError> {
        let profiles: Vec<Value> = entries_of(db, "macos")
            .iter()
            .filter_map(|e| e.get("profile").cloned())
            .collect();
        if let Some(w) = db["macos"].get("arch_weights") {
            arch_weights_cover(w, &profiles)
                .map_err(|m| SpecError::new(400, "invalid_database", m))?;
        }
        let own: Vec<String> = db["macos"]
            .get("macos_versions")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.get("product_version").and_then(Value::as_str))
            .map(str::to_string)
            .collect();
        let pool = if own.is_empty() {
            bundled_product_versions()
        } else {
            own
        };
        for p in &profiles {
            // Without explicit min_macos, kin-computer applies the matched bundled base template's floor.
            let s = |k: &str| p.get(k).and_then(Value::as_str);
            let model = s("model_identifier").unwrap_or("?");
            let min = effective_min_macos(
                model,
                s("arch").unwrap_or(""),
                s("chip_brand"),
                s("model_name"),
                s("min_macos"),
            );
            if !pool_has_release_for(&pool, min) {
                return Err(SpecError::new(
                    400,
                    "invalid_database",
                    format!(
                        "macOS 模板 {model} 的 min_macos {min} 高于版本池中的所有版本（{}；未带 macos_versions 时用 kin-computer 内置版本池），kin-computer 会拒收整个库",
                        pool.join(" / ")
                    ),
                ));
            }
        }
        Ok(())
    }

    fn merge_mac_extras(section: &mut Map<String, Value>, corpus: Option<&Value>) {
        let Some(c) = corpus else { return };
        if let Some(new) = c.get("macos_versions").and_then(Value::as_array) {
            let mut list = section
                .get("macos_versions")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for v in new {
                let pv = v.get("product_version");
                if !list.iter().any(|x| x.get("product_version") == pv) {
                    list.push(v.clone());
                }
            }
            list.truncate(MAX_MACOS_VERSIONS);
            section.insert("macos_versions".into(), Value::Array(list));
        }
        if let Some(new) = c.get("apple_ouis").and_then(Value::as_array) {
            let mut list = section
                .get("apple_ouis")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            for o in new {
                if !list.contains(o) {
                    list.push(o.clone());
                }
            }
            list.truncate(MAX_APPLE_OUIS);
            section.insert("apple_ouis".into(), Value::Array(list));
        }
        if let Some(w) = c.get("arch_weights") {
            section.insert("arch_weights".into(), w.clone());
        }
    }

    pub fn delete_database_entry(
        &self,
        actor: Option<&str>,
        id: &str,
        now: &str,
    ) -> Result<(), SpecError> {
        if !ENTRY_ID.is_match(id) {
            return Err(SpecError::not_found());
        }
        let _g = self.lock();
        let mut db = self.database()?;
        let mut hit = false;
        for kind in ["linux", "windows", "macos", "pc"] {
            if let Some(list) = db
                .get_mut(kind)
                .and_then(|s| s.get_mut("entries"))
                .and_then(Value::as_array_mut)
            {
                let before = list.len();
                list.retain(|e| e.get("id").and_then(Value::as_str) != Some(id));
                hit |= list.len() != before;
            }
        }
        if !hit {
            return Err(SpecError::not_found());
        }
        Self::check_final_database(&db)?;
        db["updated_at"] = json!(now);
        db["updated_by"] = json!(actor);
        self.write_json(&self.db_path(), &db)
    }

    pub fn clear_database(
        &self,
        actor: Option<&str>,
        kind: &str,
        now: &str,
    ) -> Result<usize, SpecError> {
        let kinds: &[&str] = match kind {
            "macos" => &["macos"],
            "linux" | "pc" => &["linux"],
            "windows" => &["windows"],
            "all" => &["linux", "windows", "macos"],
            _ => {
                return Err(SpecError::new(
                    400,
                    "invalid_kind",
                    "kind 应为 linux、windows、macos、pc 或 all",
                ));
            }
        };
        let _g = self.lock();
        let mut db = self.database()?;
        let mut removed = 0;
        for k in kinds {
            removed += entries_of(&db, k).len();
            db[*k] = json!({ "entries": [] });
            if *k == "linux" {
                if let Some(o) = db.as_object_mut() {
                    o.remove("pc");
                }
            }
        }
        if kind == "all" {
            db["stripped_fields"] = json!({});
        }
        db["updated_at"] = json!(now);
        db["updated_by"] = json!(actor);
        self.write_json(&self.db_path(), &db)?;
        Ok(removed)
    }

    pub fn resolve(&self, req: &SourceRequest) -> Result<Value, SpecError> {
        match req.source {
            ComputerSource::Builtin | ComputerSource::Synthetic => Err(SpecError::new(
                400,
                "invalid_computer_source",
                "内置真机池或算法合成模式不需要解析自定义库",
            )),
            ComputerSource::CustomSpec => {
                let id = req.spec_id.as_deref().ok_or_else(|| {
                    SpecError::new(
                        400,
                        "computer_spec_required",
                        "computer_source=custom_spec 需要 computer_spec_id",
                    )
                })?;
                self.get_spec(id)?.ok_or_else(SpecError::not_found)
            }
            ComputerSource::UserDb | ComputerSource::MergedPreferUser => {
                match req.db_id.as_deref() {
                    None | Some(SHARED_DB_ID) => self.database(),
                    Some(_) => Err(SpecError::not_found()),
                }
            }
        }
    }

    pub fn slot_dir(&self, vm_id: &str) -> Option<PathBuf> {
        VM_ID
            .is_match(vm_id)
            .then(|| self.root.join("slots").join(vm_id))
    }

    pub fn export_slot_pin(&self, vm_id: &str, dest: &Path) -> std::io::Result<bool> {
        let Some(dir) = self.slot_dir(vm_id) else {
            return Ok(false);
        };
        match self.checked_dir(&dir, false) {
            Ok(true) => {}
            Ok(false) => return Ok(false),
            Err(e) => return Err(std::io::Error::other(e.message)),
        }
        let mut copied = false;
        for f in PINNED_FILES {
            let bytes = match read_regular(&dir.join(f), MAX_PAYLOAD_BYTES as u64) {
                Ok(b) => b,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            if !copied {
                fs::DirBuilder::new().mode(0o700).create(dest)?;
                copied = true;
            }
            write_private_atomic(&dest.join(f), &bytes)?;
        }
        Ok(copied)
    }

    pub fn forget_slot_pin(&self, vm_id: &str) {
        if let Some(dir) = self.safe_slot_dir(vm_id) {
            let _ = fs::remove_dir_all(dir);
        }
    }

    pub fn import_slot_pin(
        &self,
        vm_id: &str,
        src: &Path,
        file: &str,
        sha256: &str,
    ) -> Result<(), SpecError> {
        let damaged = || {
            SpecError::new(
                409,
                "computer_spec_snapshot_missing",
                "回收站中的固定副本缺失或与槽位记录不一致",
            )
        };
        if !PINNED_FILES.contains(&file) || sha256.is_empty() {
            return Err(damaged());
        }
        let bytes =
            read_regular(&src.join(file), MAX_PAYLOAD_BYTES as u64).map_err(|_| damaged())?;
        if sha256_hex(&bytes) != sha256 {
            return Err(damaged());
        }
        let dir = self
            .slot_dir(vm_id)
            .ok_or_else(|| SpecError::new(400, "invalid_id", "槽位 id 无效"))?;
        self.ensure_dir(&dir)?;
        for f in PINNED_FILES {
            if f != file {
                let _ = fs::remove_file(dir.join(f));
            }
        }
        write_private_atomic(&dir.join(file), &bytes).map_err(io_error)
    }

    /// `merged_prefer_user` with empty DB pins nothing (entries=0) and falls back to builtin; `user_db` fails.
    pub fn pin_for_slot(
        &self,
        vm_id: &str,
        source: ComputerSource,
        doc: &Value,
        target_os: &str,
        now: &str,
    ) -> Result<Value, SpecError> {
        let dir = self
            .slot_dir(vm_id)
            .ok_or_else(|| SpecError::new(400, "invalid_id", "槽位 id 无效"))?;
        let (file, content, entries) = match source {
            ComputerSource::CustomSpec => {
                if doc.get("os").and_then(Value::as_str) != Some(target_os) {
                    return Err(SpecError::new(
                        400,
                        "computer_os_mismatch",
                        "模拟计算机系统与所选自定义规格的系统不一致",
                    ));
                }
                (Some("spec.json"), spec_kin_file(doc), 1)
            }
            ComputerSource::UserDb | ComputerSource::MergedPreferUser => {
                let (file, kind) = match target_os {
                    "macos" => ("macos-corpus.json", "macos"),
                    "windows" => ("windows-corpus.json", "windows"),
                    _ => ("linux-corpus.json", "linux"),
                };
                let n = entries_of(doc, kind).len();
                if n == 0 {
                    if source == ComputerSource::UserDb {
                        return Err(database_empty_error(target_os));
                    }
                    (None, Value::Null, 0)
                } else {
                    (Some(file), corpus_of(doc, kind), n)
                }
            }
            ComputerSource::Builtin | ComputerSource::Synthetic => {
                return Err(SpecError::new(
                    400,
                    "invalid_computer_source",
                    "内置真机池或算法合成模式不需要固定副本",
                ));
            }
        };
        self.ensure_dir(&dir)?;
        for f in PINNED_FILES {
            if Some(f) != file {
                let _ = fs::remove_file(dir.join(f));
            }
        }
        let id_key = if source == ComputerSource::CustomSpec {
            "spec_id"
        } else {
            "db_id"
        };
        let mut snap = json!({
            "source": source.as_str(),
            id_key: doc.get("id").cloned().unwrap_or(Value::Null),
            "name": doc.get("name").cloned().unwrap_or(Value::Null),
            "os": target_os,
            "file": file,
            "entries": entries,
            "pinned_at": now,
        });
        if let Some(f) = file {
            // Must be compact JSON: kin-computer's 2 MiB cap counts serialized bytes.
            let text = serde_json::to_vec(&content)
                .map_err(|e| SpecError::new(500, "storage_failed", format!("序列化失败：{e}")))?;
            if text.len() > MAX_PAYLOAD_BYTES {
                return Err(corpus_too_large(target_os));
            }
            write_private_atomic(&dir.join(f), &text).map_err(io_error)?;
            snap["sha256"] = json!(sha256_hex(&text));
        }
        if let Some(m) = source.corpus_mode() {
            snap["corpus_mode"] = json!(m);
        }
        if source == ComputerSource::CustomSpec {
            let hw = doc.get("hardware");
            let pick = |k: &str| hw.and_then(|h| h.get(k)).cloned().unwrap_or(Value::Null);
            snap["summary"] = if target_os == "macos" {
                json!({ "model": pick("model_identifier"), "chip": pick("chip_brand"), "ram_gb": pick("ram_gb") })
            } else {
                json!({ "model": pick("product_name"), "cpu": pick("cpu_model"), "ram_gb": pick("ram_gb") })
            };
        }
        Ok(snap)
    }

    pub fn unpin_slot(&self, vm_id: &str) {
        if let Some(dir) = self.safe_slot_dir(vm_id) {
            let _ = fs::remove_dir_all(dir);
        }
    }

    /// Removes orphan pins older than `grace_ms` so in-flight creates between pinning and record write are spared.
    pub fn sweep_orphan_pins(
        &self,
        keep: &dyn Fn(&str) -> bool,
        now_ms: i64,
        grace_ms: i64,
    ) -> Vec<String> {
        let slots = self.root.join("slots");
        if !matches!(self.checked_dir(&slots, false), Ok(true)) {
            return Vec::new();
        }
        let Ok(rd) = fs::read_dir(&slots) else {
            return Vec::new();
        };
        let mut removed = Vec::new();
        for e in rd.flatten() {
            let Ok(id) = e.file_name().into_string() else {
                continue;
            };
            if !VM_ID.is_match(&id) || keep(&id) {
                continue;
            }
            let modified_ms = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64);
            if modified_ms.is_none_or(|ms| ms + grace_ms > now_ms) {
                continue;
            }
            if !e.file_type().is_ok_and(|t| t.is_dir()) {
                continue;
            }
            if fs::remove_dir_all(e.path()).is_ok() {
                removed.push(id);
            }
        }
        removed.sort();
        removed
    }
}

pub fn sweep_orphan_slot_pins(
    project_root: &str,
    env: &SlotEnv,
    trash: &crate::trash::SlotTrash,
    now_ms: i64,
) -> Result<Vec<String>, String> {
    // Entry names are `<id>.<epoch_ms>.<hex>`; unreadable/damaged bin entries still protect their slot's pin.
    let held: std::collections::HashSet<String> = trash
        .list_all()
        .map_err(|e| format!("list trash: {e}"))?
        .into_iter()
        .filter_map(|l| l.name.split('.').next().map(str::to_string))
        .collect();
    let vms = Path::new(project_root).join("vms");
    let keep = |id: &str| held.contains(id) || vms.join(format!("{id}.json")).exists();
    let store = ComputerSpecStore::new(computer_specs_root(project_root, env));
    Ok(store.sweep_orphan_pins(&keep, now_ms, crate::trash::UNFINISHED_GRACE_MS))
}

fn corpus_of(doc: &Value, kind: &str) -> Value {
    let profiles: Vec<Value> = entries_of(doc, kind)
        .iter()
        .filter_map(|e| e.get("profile").cloned())
        .collect();
    if kind != "macos" {
        return Value::Array(profiles);
    }
    let mut corpus = json!({ "schema_version": 2, "profiles": profiles });
    for k in ["macos_versions", "apple_ouis", "arch_weights"] {
        if let Some(v) = doc["macos"].get(k).filter(|v| match v {
            Value::Array(a) => !a.is_empty(),
            v => !v.is_null(),
        }) {
            corpus[k] = v.clone();
        }
    }
    corpus
}

fn corpus_too_large(os: &str) -> SpecError {
    SpecError::new(
        400,
        "corpus_too_large",
        format!(
            "{} 模板合计超过 2 MiB（kin-computer 单个语料文件上限），未保存。请删减模板或改用「按系统替换」。",
            if os == "macos" { "macOS" } else { "PC" }
        ),
    )
}

fn database_empty_error(os: &str) -> SpecError {
    SpecError::new(
        400,
        "computer_db_empty",
        match os {
            "macos" => {
                "共享真机数据库还没有 macOS 机型模板。请先在「规格」页导入，或改选算法生成的虚拟机环境。"
            }
            "windows" => {
                "共享真机数据库还没有 Windows 机型模板。请先在「规格」页导入，或改选算法生成的虚拟机环境。"
            }
            _ => {
                "共享真机数据库还没有 Linux DMI 模板。请先在「规格」页导入，或改选算法生成的虚拟机环境。"
            }
        },
    )
}

pub fn database_supports(doc: &Value, os: &str) -> bool {
    match os {
        "linux" => !entries_of(doc, "linux").is_empty(),
        "windows" => !entries_of(doc, "windows").is_empty(),
        "macos" => !entries_of(doc, "macos").is_empty(),
        _ => false,
    }
}

pub fn database_empty(os: &str) -> SpecError {
    database_empty_error(os)
}
