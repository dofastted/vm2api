use serde_json::{Map, Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use vm2_crag::kernel_catalog::CatalogEnv;

pub const WRAP_CLI_BIN: &str = "cli-node";
pub const CC_NODE_BIN: &str = "cc-node";
pub const WRAP_CLI_FILES: [&str; 2] = [WRAP_CLI_BIN, CC_NODE_BIN];
pub const WRAP_KERNEL_BIN: &str = "kin-kernel.bin";
pub const WRAP_KERNEL_WRAPPER: &str = "kin-kernel";
pub const WRAP_GLIBC_DIR: &str = "glibc239";
const SECRET_NAMES: [&str; 5] = [
    "credentials.json",
    ".credentials.json",
    "oauth.json",
    ".claude.json",
    "internal.token",
];

pub fn wrap_kernel_wrapper_script() -> String {
    format!(
        r#"#!/bin/sh
DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
if [ -z "$JOB_IDLE_SECS" ]; then
  CONF=
  PREV=
  for ARG in "$@"; do
    [ "$PREV" = "--config" ] && CONF=$ARG
    PREV=$ARG
  done
  if [ -n "$CONF" ] && [ -r "$CONF" ]; then
    IDLE=$(grep -o '"idle_timeout_seconds": *[0-9]*' "$CONF" | head -n 1 | tr -dc '0-9')
    [ -n "$IDLE" ] && [ "$IDLE" -gt 0 ] && export JOB_IDLE_SECS="$IDLE"
  fi
fi
BIN="$DIR/{bin}"
LOADER="$DIR/{glibc}/ld-linux-x86-64.so.2"
if [ -x "$LOADER" ] && [ -x "$BIN" ]; then
  exec "$LOADER" --library-path "$DIR/{glibc}" "$BIN" "$@"
fi
if [ -x "$BIN" ]; then
  exec "$BIN" "$@"
fi
exec "$DIR/{wrapper}.real" "$@"
"#,
        bin = WRAP_KERNEL_BIN,
        glibc = WRAP_GLIBC_DIR,
        wrapper = WRAP_KERNEL_WRAPPER
    )
}

fn pretty(v: &Value) -> String {
    vm2_slot::jscompat_local::json::stringify_pretty(&vm2_slot::json_bridge::from_serde(v))
}

fn is_file(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_file())
}

fn is_dir(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| m.is_dir())
}

pub fn inspect_linux_amd64_elf(b: &[u8]) -> Value {
    let fail = |code: &str, error: &str| json!({ "ok": false, "code": code, "error": error });
    if b.len() < 64 {
        return fail(
            "kernel_too_small",
            "kernel binary is too small to be an ELF",
        );
    }
    if b[..4] != [0x7f, 0x45, 0x4c, 0x46] {
        return fail("kernel_not_elf", "kernel binary is not ELF");
    }
    if b[4] != 2 {
        return fail("kernel_not_elf64", "kernel binary is not ELF64");
    }
    if b[5] != 1 {
        return fail("kernel_not_le", "kernel binary is not little-endian ELF");
    }
    if u16::from_le_bytes([b[18], b[19]]) != 62 {
        return fail("kernel_not_amd64", "kernel binary is not linux amd64");
    }
    json!({ "ok": true, "size": b.len() })
}

pub fn inspect_wrap_cli_dir(dir: &str) -> Value {
    if dir.is_empty() || !Path::new(dir).exists() {
        let shown = if dir.is_empty() { "(unset)" } else { dir };
        return json!({ "ok": false, "code": "wrap_cli_template_missing", "error": format!("wrap CLI template missing: {shown}") });
    }
    let d = Path::new(dir);
    if !is_file(&d.join(WRAP_CLI_BIN)) {
        return json!({ "ok": false, "code": "wrap_cli_incomplete", "error": format!("wrap CLI missing {WRAP_CLI_BIN}") });
    }
    if !is_file(&d.join(WRAP_KERNEL_BIN)) && !is_file(&d.join(WRAP_KERNEL_WRAPPER)) {
        return json!({ "ok": false, "code": "wrap_cli_incomplete", "error": "wrap CLI missing kin-kernel" });
    }
    json!({
        "ok": true,
        "dir": dir,
        "kernel_bin": is_file(&d.join(WRAP_KERNEL_BIN)),
        "glibc_shim": is_dir(&d.join(WRAP_GLIBC_DIR)),
        "wrapper": is_file(&d.join(WRAP_KERNEL_WRAPPER)),
    })
}

fn same_file(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (fs::metadata(a), fs::metadata(b)) {
        (Ok(x), Ok(y)) => x.dev() == y.dev() && x.ino() == y.ino(),
        _ => false,
    }
}

fn files_equal(a: &Path, b: &Path) -> bool {
    match (fs::read(a), fs::read(b)) {
        (Ok(x), Ok(y)) => x == y,
        _ => false,
    }
}

/// Atomic copy + rename; never unlink dest first because bind-mounted files detach from slots.
fn replace_file(src: &Path, dest: &Path) -> std::io::Result<bool> {
    if src == dest || same_file(src, dest) || files_equal(src, dest) {
        return Ok(false);
    }
    if let Some(p) = dest.parent() {
        fs::create_dir_all(p)?;
    }
    let tmp = tmp_path(dest);
    fs::copy(src, &tmp)?;
    let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755));
    if let Err(e) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(true)
}

fn tmp_path(dest: &Path) -> PathBuf {
    let name = dest
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    dest.with_file_name(format!(".{name}.{}.new", std::process::id()))
}

fn copy_dir(src: &Path, dest: &Path) -> std::io::Result<()> {
    if !is_dir(src) {
        return Ok(());
    }
    fs::create_dir_all(dest)?;
    let mut names: Vec<_> = fs::read_dir(src)?
        .filter_map(|e| e.ok())
        .map(|e| e.file_name())
        .collect();
    names.sort();
    for name in names {
        let n = name.to_string_lossy().to_string();
        if SECRET_NAMES.contains(&n.as_str()) {
            continue;
        }
        let from = src.join(&name);
        let to = dest.join(&name);
        let Ok(st) = fs::symlink_metadata(&from) else {
            continue;
        };
        if st.is_dir() {
            copy_dir(&from, &to)?;
        } else if st.is_file() {
            replace_file(&from, &to)?;
        }
    }
    Ok(())
}

fn write_wrapper(dest_dir: &Path) -> std::io::Result<()> {
    let wrapper = dest_dir.join(WRAP_KERNEL_WRAPPER);
    let body = wrap_kernel_wrapper_script();
    if fs::read_to_string(&wrapper).is_ok_and(|t| t == body) {
        return Ok(());
    }
    let tmp = dest_dir.join(format!(".{WRAP_KERNEL_WRAPPER}.{}.new", std::process::id()));
    write_mode(&tmp, body.as_bytes(), 0o755)?;
    match fs::remove_file(&wrapper) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
    }
    fs::rename(&tmp, &wrapper)
}

fn write_mode(p: &Path, bytes: &[u8], mode: u32) -> std::io::Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(p)?;
    f.write_all(bytes)
}

fn write_kernel_bytes(dest: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(p) = dest.parent() {
        fs::create_dir_all(p)?;
    }
    let tmp = tmp_path(dest);
    write_mode(&tmp, bytes, 0o755)?;
    if let Err(e) = fs::rename(&tmp, dest) {
        let _ = fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

#[derive(Clone, Debug)]
pub struct WrapFiles {
    pub catalog: CatalogEnv,
    pub native_cli_capture: bool,
    pub now_ms: fn() -> i64,
}

fn io_err(e: std::io::Error) -> Value {
    json!({ "ok": false, "code": "kernel_write_failed", "error": e.to_string() })
}

fn file_info(p: &Path) -> Option<Value> {
    if !is_file(p) {
        return None;
    }
    let st = fs::metadata(p).ok()?;
    let mtime = st
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| vm2_slot::util::iso_from_ms(d.as_millis() as i64))
        .unwrap_or_default();
    Some(json!({ "path": p.to_string_lossy(), "size": st.len(), "mtime": mtime }))
}

fn payload_answer(source: &str, info: Option<Value>) -> Value {
    let i = info.unwrap_or(Value::Null);
    json!({
        "source": if i.is_null() { "missing" } else { source },
        "path": i.get("path").cloned().unwrap_or(json!("")),
        "size": i.get("size").cloned().unwrap_or(json!(0)),
        "mtime": i.get("mtime").cloned().unwrap_or(json!("")),
    })
}

impl WrapFiles {
    fn root(&self) -> &Path {
        &self.catalog.package.project_root
    }

    pub fn template_dir(&self) -> Result<PathBuf, Value> {
        self.catalog.wrap_cli_template_dir().map_err(|_| {
            json!({ "ok": false, "code": "kernel_cache_invalid", "error": "内核缓存选择无效或不可读，请重新拉取内核" })
        })
    }

    fn kernel_bin_env(&self) -> String {
        self.catalog.kernel_bin.trim().to_string()
    }

    fn has_custom_override(&self) -> bool {
        let k = self.kernel_bin_env();
        !k.is_empty()
            && vm2_crag::fsx::resolve(Path::new(&k))
                != vm2_crag::fsx::resolve(&self.root().join("bin").join("kin-kernel"))
    }

    fn configured_kernel_path(&self) -> Result<Option<PathBuf>, Value> {
        if !self.has_custom_override() && self.catalog.wrap_cli_root.trim().is_empty() {
            let cached = vm2_crag::package::cached_package_root_pub(
                &self.root().join("share/wrap-cli-releases"),
                "amd64",
            )
            .map_err(|_| json!({ "ok": false, "code": "kernel_cache_invalid", "error": "内核缓存选择无效或不可读，请重新拉取内核" }))?;
            if let Some(c) = cached {
                if !is_file(&c.join(WRAP_KERNEL_BIN)) {
                    return Err(
                        json!({ "ok": false, "code": "kernel_cache_invalid", "error": "cli-node 缓存缺少 kin-kernel，请重新拉取" }),
                    );
                }
                return Ok(Some(c.join(WRAP_KERNEL_BIN)));
            }
        }
        let env = PathBuf::from(self.kernel_bin_env());
        if !self.kernel_bin_env().is_empty() && is_file(&env) {
            return Ok(Some(env));
        }
        let bundled = self.root().join("bin").join("kin-kernel");
        Ok(is_file(&bundled).then_some(bundled))
    }

    pub fn kernel_payload_path(&self, dir: &Path) -> Result<PathBuf, Value> {
        if let Some(c) = self.configured_kernel_path()? {
            return Ok(c);
        }
        let bin = dir.join(WRAP_KERNEL_BIN);
        if is_file(&bin) {
            return Ok(bin);
        }
        Ok(dir.join(WRAP_KERNEL_WRAPPER))
    }

    pub fn describe_kernel_payload(&self, dir: &Path) -> Result<Value, Value> {
        let configured = self.configured_kernel_path()?;
        let bin = dir.join(WRAP_KERNEL_BIN);
        let wrap = dir.join(WRAP_KERNEL_WRAPPER);
        let chosen = configured.clone().or_else(|| {
            if is_file(&bin) {
                Some(bin)
            } else if is_file(&wrap) {
                Some(wrap)
            } else {
                None
            }
        });
        let info = chosen.as_deref().and_then(file_info);
        let source = if configured.is_some() {
            "configured"
        } else if chosen.is_some() {
            "sample"
        } else {
            "missing"
        };
        Ok(json!({
            "source": source,
            "path": info.as_ref().and_then(|i| i.get("path").cloned()).unwrap_or(json!("")),
            "size": info.as_ref().and_then(|i| i.get("size").cloned()).unwrap_or(json!(0)),
            "mtime": info.as_ref().and_then(|i| i.get("mtime").cloned()).unwrap_or(json!("")),
        }))
    }

    pub fn cli_payload_path(&self, name: &str, dir: &Path) -> PathBuf {
        let selected = dir.join(name);
        if is_file(&selected) || name != CC_NODE_BIN {
            return selected;
        }
        let env = self.catalog.wrap_cli_root.trim();
        let factory = if env.is_empty() {
            self.root().join("share").join("wrap-cli")
        } else {
            PathBuf::from(env)
        };
        factory.join(name)
    }

    pub fn describe(&self) -> Value {
        let dir = match self.template_dir() {
            Ok(d) => d,
            Err(e) => {
                return json!({ "ok": false, "code": e["code"], "error": e["error"], "dir": "", "meta": null });
            }
        };
        let ds = dir.to_string_lossy().to_string();
        let inspect = inspect_wrap_cli_dir(&ds);
        let meta = fs::read_to_string(dir.join("SAMPLE.json"))
            .ok()
            .and_then(|t| vm2_crag::js::parse(&t))
            .unwrap_or(Value::Null);
        let mut o = inspect.as_object().cloned().unwrap_or_default();
        o.insert("dir".into(), json!(ds));
        o.insert("meta".into(), meta);
        let kernel = self.describe_kernel_payload(&dir).unwrap_or_else(|e| e);
        o.insert("kernel".into(), kernel);
        o.insert(
            "cli_node".into(),
            payload_answer(
                "sample",
                file_info(&self.cli_payload_path(WRAP_CLI_BIN, &dir)),
            ),
        );
        o.insert(
            "cc_node".into(),
            payload_answer(
                "sample",
                file_info(&self.cli_payload_path(CC_NODE_BIN, &dir)),
            ),
        );
        Value::Object(o)
    }

    fn sample_json(&self, fields: Vec<(&str, Value)>) -> String {
        let mut m = Map::new();
        for (k, v) in fields {
            m.insert(k.into(), v);
        }
        format!("{}\n", pretty(&Value::Object(m)))
    }

    fn now_iso(&self) -> String {
        vm2_slot::util::iso_from_ms((self.now_ms)())
    }

    pub fn make(&self, glibc_vm: &str) -> Value {
        let mut glibc_from = PathBuf::new();
        if !glibc_vm.is_empty() {
            let candidate = self
                .root()
                .join("vms")
                .join(glibc_vm)
                .join("cli-home")
                .join(".kin")
                .join(WRAP_GLIBC_DIR);
            if candidate.exists() {
                glibc_from = candidate;
            }
        }
        let dest = match self.template_dir() {
            Ok(d) => d,
            Err(e) => return e,
        };
        let run = || -> Result<Value, Value> {
            fs::create_dir_all(&dest).map_err(io_err)?;
            let kernel_dest = dest.join(WRAP_KERNEL_BIN);
            let kernel_src = self.kernel_payload_path(&dest)?;
            if is_file(&kernel_src)
                && vm2_crag::fsx::resolve(&kernel_src) != vm2_crag::fsx::resolve(&kernel_dest)
            {
                replace_file(&kernel_src, &kernel_dest).map_err(io_err)?;
            }
            let glibc_dest = dest.join(WRAP_GLIBC_DIR);
            if !is_dir(&glibc_dest) && !glibc_from.as_os_str().is_empty() && is_dir(&glibc_from) {
                copy_dir(&glibc_from, &glibc_dest).map_err(io_err)?;
            }
            write_wrapper(&dest).map_err(io_err)?;
            let check = inspect_wrap_cli_dir(&dest.to_string_lossy());
            if check["ok"] != Value::Bool(true) {
                let mut c = check.clone();
                c["error"] = json!(format!(
                    "{}。单独制作需要 share/wrap-cli 已有 cli-node（旧 cc 平面可选 cc-node）；kernel 可从主机 kin-kernel 补。不要从正在跑 wrap 的槽原地覆盖。",
                    check["error"].as_str().unwrap_or("")
                ));
                return Ok(c);
            }
            let text = self.sample_json(vec![
                ("source", json!("manual")),
                ("source_vm", json!("")),
                ("captured_at", json!(self.now_iso())),
                ("files", json!(WRAP_CLI_FILES)),
                ("kernel", json!(WRAP_KERNEL_BIN)),
                ("glibc_shim", json!(is_dir(&glibc_dest))),
            ]);
            fs::write(dest.join("SAMPLE.json"), text).map_err(io_err)?;
            Ok(inspect_wrap_cli_dir(&dest.to_string_lossy()))
        };
        run().unwrap_or_else(|e| e)
    }

    pub fn capture(&self, vm: &Value) -> Value {
        let id = vm.get("id").and_then(Value::as_str).unwrap_or("");
        if id.is_empty() {
            return json!({ "ok": false, "code": "vm_required", "error": "projectRoot and vm id required" });
        }
        let dest = match self.template_dir() {
            Ok(d) => d,
            Err(e) => return e,
        };
        if self.native_cli_capture {
            return json!({ "ok": false, "code": "native_cli_capture_unsupported", "error": "Do not promote a native slot into the portable template" });
        }
        let src = self
            .root()
            .join("vms")
            .join(id)
            .join("cli-home")
            .join(".kin");
        let status = inspect_wrap_cli_dir(&src.to_string_lossy());
        if status["ok"] != Value::Bool(true) {
            return json!({
                "ok": false,
                "code": status.get("code").cloned().unwrap_or(json!("wrap_cli_incomplete")),
                "error": format!("slot {id} is not a usable wrap sample: {}", status["error"].as_str().unwrap_or("")),
            });
        }
        let staging = std::env::temp_dir().join(format!(
            "kin-wrap-sample-{}-{}",
            std::process::id(),
            (self.now_ms)()
        ));
        let run = || -> Result<Value, Value> {
            {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new()
                    .mode(0o700)
                    .create(&staging)
                    .map_err(io_err)?;
            }
            copy_wrap_tree(&src, &staging).map_err(io_err)?;
            let check = inspect_wrap_cli_dir(&staging.to_string_lossy());
            if check["ok"] != Value::Bool(true) {
                return Ok(check);
            }
            if let Some(p) = dest.parent() {
                fs::create_dir_all(p).map_err(io_err)?;
            }
            let bak = PathBuf::from(format!("{}.bak", dest.display()));
            if dest.exists() {
                let _ = fs::remove_dir_all(&bak);
                fs::rename(&dest, &bak).map_err(io_err)?;
            }
            cp_recursive(&staging, &dest).map_err(io_err)?;
            let text = self.sample_json(vec![
                ("source_vm", json!(id)),
                ("captured_at", json!(self.now_iso())),
                ("files", json!(WRAP_CLI_FILES)),
                ("kernel", json!(WRAP_KERNEL_BIN)),
                ("glibc_shim", json!(is_dir(&dest.join(WRAP_GLIBC_DIR)))),
            ]);
            fs::write(dest.join("SAMPLE.json"), text).map_err(io_err)?;
            Ok(inspect_wrap_cli_dir(&dest.to_string_lossy()))
        };
        let out = run().unwrap_or_else(|e| e);
        let _ = fs::remove_dir_all(&staging);
        out
    }

    fn kernel_write_targets(&self, dest_dir: &Path) -> Vec<PathBuf> {
        let mut seen = Vec::<PathBuf>::new();
        let mut add = |p: PathBuf| {
            let abs = vm2_crag::fsx::resolve(&p);
            if !seen.contains(&abs) {
                seen.push(abs);
            }
        };
        add(dest_dir.join(WRAP_KERNEL_BIN));
        add(self.root().join("bin").join("kin-kernel"));
        let env = self.kernel_bin_env();
        if !env.is_empty() {
            let abs = vm2_crag::fsx::resolve(Path::new(&env));
            let root = vm2_crag::fsx::resolve(self.root());
            if abs == root || abs.starts_with(&root) {
                add(abs);
            }
        }
        seen
    }

    pub fn replace_kernel(&self, bytes: &[u8], source: &str, release_tag: &str) -> Value {
        let check = inspect_linux_amd64_elf(bytes);
        if check["ok"] != Value::Bool(true) {
            return check;
        }
        let src = {
            let t = source.trim();
            let t: String = t.chars().take(32).collect();
            if t.is_empty() {
                "upload".to_string()
            } else {
                t
            }
        };
        let tag = if is_release_tag_exact(release_tag.trim()) {
            release_tag.trim().to_string()
        } else {
            String::new()
        };
        let dest = match self.template_dir() {
            Ok(d) => d,
            Err(e) => return e,
        };
        let run = || -> Result<Value, Value> {
            fs::create_dir_all(&dest).map_err(io_err)?;
            let mut written = Vec::new();
            for t in self.kernel_write_targets(&dest) {
                write_kernel_bytes(&t, bytes).map_err(io_err)?;
                written.push(json!(t.to_string_lossy()));
            }
            write_wrapper(&dest).map_err(io_err)?;
            let mut meta = fs::read_to_string(dest.join("SAMPLE.json"))
                .ok()
                .and_then(|t| vm2_crag::js::parse(&t))
                .and_then(|v| v.as_object().cloned())
                .unwrap_or_default();
            for (k, v) in [
                ("source", json!(src)),
                ("captured_at", json!(self.now_iso())),
                ("files", json!(WRAP_CLI_FILES)),
                ("kernel", json!(WRAP_KERNEL_BIN)),
                ("glibc_shim", json!(is_dir(&dest.join(WRAP_GLIBC_DIR)))),
            ] {
                meta.insert(k.into(), v);
            }
            if tag.is_empty() {
                meta.shift_remove("release_tag");
            } else {
                meta.insert("release_tag".into(), json!(tag));
            }
            fs::write(
                dest.join("SAMPLE.json"),
                format!("{}\n", pretty(&Value::Object(meta))),
            )
            .map_err(io_err)?;
            let described = self.describe();
            let mut o = described.as_object().cloned().unwrap_or_default();
            let sample_ok = described.get("ok").cloned().unwrap_or(Value::Null);
            o.insert("ok".into(), Value::Bool(true));
            o.insert("sample_ok".into(), sample_ok);
            o.insert("written".into(), Value::Array(written));
            Ok(Value::Object(o))
        };
        run().unwrap_or_else(|e| e)
    }

    pub fn replace_cli(&self, bytes: &[u8], name: &str) -> Value {
        let check = inspect_linux_amd64_elf(bytes);
        if check["ok"] != Value::Bool(true) {
            return json!({
                "ok": false,
                "code": format!("{}_not_elf", name.replacen('-', "_", 1)),
                "error": check.get("error").and_then(Value::as_str).map(str::to_string).unwrap_or_else(|| format!("{name} binary is not a linux amd64 ELF")),
            });
        }
        let dest = match self.template_dir() {
            Ok(d) => d,
            Err(e) => return e,
        };
        let run = || -> Result<Value, Value> {
            fs::create_dir_all(&dest).map_err(io_err)?;
            let f = dest.join(name);
            write_kernel_bytes(&f, bytes).map_err(io_err)?;
            Ok(json!({ "ok": true, "written": [f.to_string_lossy()], "size": bytes.len() }))
        };
        run().unwrap_or_else(|e| e)
    }

    pub fn replace_crag_kernel(&self, bytes: &[u8]) -> Value {
        let check = inspect_linux_amd64_elf(bytes);
        if check["ok"] != Value::Bool(true) {
            return json!({ "ok": false, "code": check.get("code").cloned().unwrap_or(json!("kernel_not_elf")), "error": check["error"] });
        }
        let dest_dir = self.root().join("share").join("crag");
        let run = || -> Result<Value, Value> {
            fs::create_dir_all(&dest_dir).map_err(io_err)?;
            let dest = dest_dir.join("kin-kernel");
            write_kernel_bytes(&dest, bytes).map_err(io_err)?;
            Ok(
                json!({ "ok": true, "written": [dest.to_string_lossy()], "size": bytes.len(), "dataplane": "crag" }),
            )
        };
        run().unwrap_or_else(|e| e)
    }
}

fn is_release_tag_exact(t: &str) -> bool {
    vm2_crag::kernel_catalog::is_release_tag(t) && t == t.trim()
}

fn copy_wrap_tree(src: &Path, dest: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dest)?;
    for name in WRAP_CLI_FILES {
        let from = src.join(name);
        if !is_file(&from) || SECRET_NAMES.contains(&name) {
            continue;
        }
        replace_file(&from, &dest.join(name))?;
    }
    let glibc = src.join(WRAP_GLIBC_DIR);
    if is_dir(&glibc) {
        copy_dir(&glibc, &dest.join(WRAP_GLIBC_DIR))?;
    }
    let bin = if is_file(&src.join(WRAP_KERNEL_BIN)) {
        src.join(WRAP_KERNEL_BIN)
    } else {
        src.join(WRAP_KERNEL_WRAPPER)
    };
    if is_file(&bin) {
        replace_file(&bin, &dest.join(WRAP_KERNEL_BIN))?;
    }
    write_wrapper(dest)
}

fn cp_recursive(src: &Path, dest: &Path) -> std::io::Result<()> {
    let created = !dest.exists();
    fs::create_dir_all(dest)?;
    if created {
        let mode = fs::metadata(src)?.permissions().mode() & 0o7777;
        fs::set_permissions(dest, fs::Permissions::from_mode(mode))?;
    }
    for e in fs::read_dir(src)? {
        let e = e?;
        let from = e.path();
        let to = dest.join(e.file_name());
        let st = fs::symlink_metadata(&from)?;
        if st.is_dir() {
            cp_recursive(&from, &to)?;
        } else if st.file_type().is_symlink() {
            let t = fs::read_link(&from)?;
            let _ = fs::remove_file(&to);
            std::os::unix::fs::symlink(t, &to)?;
        } else {
            fs::copy(&from, &to)?;
        }
    }
    Ok(())
}
