//! `kin-gateway crag-os-sync`: the `--crag-debian13` mode of `scripts/fetch-payload.mjs`.
//!
//! Downloads the plaintext `crag-debian13` OS assets pinned in `deploy/payload.json`
//! (`crag_debian13_release`), verified by size and sha256. The other modes of that script are
//! build and release tooling and stay there.

use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::Value;
use sha2::{Digest, Sha256};

const BASE_ASSETS: [&str; 3] = ["kin-kvm-debian-13.erofs", "vmlinuz", "initrd.img"];
const CUSTOM_ASSETS: [&str; 2] = ["vmlinuz-custom", "initrd.img-custom"];
const DEFAULT_DIR: &str = "share/os/crag-debian13";
const ATTEMPTS: u32 = 4;
/// The root filesystem is ~340 MB.
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);

const USAGE: &str = "Usage: kin-gateway crag-os-sync [options]

  --dest=DIR        Project root (default: KIN_PROJECT_ROOT, or /opt/vm2api)
  --manifest=FILE   Payload manifest (default: <dest>/deploy/payload.json)
  --check           Verify only; exit 1 when an asset is missing or different
  --if-pinned       Succeed when the manifest pins no crag-debian13 release
  -h, --help        Show this help

VM2API_PAYLOAD_BASE_URL overrides https://github.com/<repo>/releases/download.
Exit codes: 0 success, 1 failure, 64 invalid arguments";

struct Opts {
    dest: PathBuf,
    manifest: PathBuf,
    check: bool,
    if_pinned: bool,
    base: Option<String>,
}

struct Pinned {
    path: String,
    asset: String,
    release: String,
    size: u64,
    sha256: String,
}

#[derive(Debug)]
enum Outcome {
    NotPinned,
    Ok { tag: String, files: usize },
    Mismatch { tag: String, paths: Vec<String> },
    Ready { tag: String, files: usize },
}

/// `normalizeSafeRelDir`: a relative directory without `.`/`..` segments.
fn safe_dir(raw: &str) -> Result<String, String> {
    let dir = raw.trim().replace('\\', "/");
    let dir = dir.trim_matches('/');
    if dir.is_empty()
        || dir
            .split('/')
            .any(|s| s.is_empty() || s == "." || s == "..")
    {
        return Err(format!("invalid crag_debian13_release dest_dir: {raw}"));
    }
    Ok(dir.to_owned())
}

fn text<'a>(value: &'a Value, key: &str) -> &'a str {
    value.get(key).and_then(Value::as_str).unwrap_or("").trim()
}

fn pinned_asset(
    name: &str,
    entry: Option<&Value>,
    dir: &str,
    release: &str,
) -> Result<Pinned, String> {
    let entry = entry
        .filter(|v| v.is_object())
        .ok_or_else(|| format!("crag_debian13_release is missing required asset {name}"))?;
    let size = entry.get("size").and_then(Value::as_u64).unwrap_or(0);
    let sha256 = text(entry, "sha256").to_ascii_lowercase();
    if size == 0 || sha256.len() != 64 || !sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(format!(
            "crag_debian13_release asset {name} must have positive integer size and 64-hex sha256"
        ));
    }
    Ok(Pinned {
        path: format!("{dir}/{name}"),
        asset: name.to_owned(),
        release: release.to_owned(),
        size,
        sha256,
    })
}

fn populated(assets: &Value, name: &str) -> bool {
    assets.get(name).is_some_and(|e| {
        e.get("size").and_then(Value::as_u64).unwrap_or(0) > 0 || !text(e, "sha256").is_empty()
    })
}

/// `cragDebian13Files`: the base assets, then the custom kernel when one is pinned. Empty: this
/// manifest pins no release.
fn pinned_files(manifest: &Value) -> Result<Vec<Pinned>, String> {
    let Some(release) = manifest
        .get("crag_debian13_release")
        .filter(|v| v.is_object())
    else {
        return Ok(Vec::new());
    };
    let tag = text(release, "tag");
    let assets = release.get("assets").filter(|v| v.is_object());
    let any = assets.is_some_and(|a| {
        BASE_ASSETS
            .iter()
            .chain(&CUSTOM_ASSETS)
            .any(|n| populated(a, n))
    });
    if tag.is_empty() {
        return if any {
            Err("crag_debian13_release has populated assets without a release tag".into())
        } else {
            Ok(Vec::new())
        };
    }
    let raw_dir = match text(release, "dest_dir") {
        "" => DEFAULT_DIR,
        dir => dir,
    };
    let dir = safe_dir(raw_dir)?;
    let assets = assets.ok_or("crag_debian13_release.assets must be an object")?;
    let mut files = BASE_ASSETS
        .iter()
        .map(|n| pinned_asset(n, assets.get(*n), &dir, tag))
        .collect::<Result<Vec<_>, _>>()?;

    // The custom kernel: its own block, or two more entries beside the base assets.
    let custom = release.get("custom_kernel").filter(|v| !v.is_null());
    if custom.is_some_and(|c| !c.is_object()) {
        return Err("crag_debian13_release.custom_kernel must be an object when declared".into());
    }
    let nested = custom.map(|c| c.get("assets").filter(|a| a.is_object()).unwrap_or(c));
    let declared = nested
        .filter(|a| CUSTOM_ASSETS.iter().any(|n| a.get(*n).is_some()))
        .or_else(|| {
            CUSTOM_ASSETS
                .iter()
                .any(|n| assets.get(*n).is_some())
                .then_some(assets)
        });
    let custom_tag = custom.map(|c| text(c, "tag")).filter(|t| !t.is_empty());
    let pinned = custom_tag.is_some()
        || nested.is_some_and(|a| CUSTOM_ASSETS.iter().any(|n| populated(a, n)))
        || CUSTOM_ASSETS.iter().any(|n| populated(assets, n));
    if pinned {
        let map = declared.ok_or(
            "crag_debian13_release.custom_kernel is missing vmlinuz-custom / initrd.img-custom assets",
        )?;
        let dir = match custom.map(|c| text(c, "dest_dir")) {
            Some(d) if !d.is_empty() => safe_dir(d)?,
            _ => dir,
        };
        for name in CUSTOM_ASSETS {
            files.push(pinned_asset(
                name,
                map.get(name),
                &dir,
                custom_tag.unwrap_or(tag),
            )?);
        }
    }
    Ok(files)
}

fn file_matches(path: &Path, pin: &Pinned) -> Result<bool, String> {
    let mut file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if meta.len() != pin.size {
        return Ok(false);
    }
    let mut hash = Sha256::new();
    let mut buf = vec![0u8; 1 << 16];
    loop {
        let n = file
            .read(&mut buf)
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    Ok(hex(&hash.finalize()) == pin.sha256)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A verified download waiting beside its target; removed unless it is renamed over it.
struct Staged {
    temp: PathBuf,
    target: PathBuf,
}

impl Drop for Staged {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.temp);
    }
}

async fn download(
    http: &reqwest::Client,
    url: &str,
    pin: &Pinned,
    temp: &Path,
) -> Result<(), String> {
    let mut last = String::new();
    for attempt in 1..=ATTEMPTS {
        let result: Result<(), String> = async {
            let mut response = http
                .get(url)
                .send()
                .await
                .and_then(reqwest::Response::error_for_status)
                .map_err(|e| format!("GET {url}: {e}"))?;
            let mut file =
                fs::File::create(temp).map_err(|e| format!("{}: {e}", temp.display()))?;
            let mut hash = Sha256::new();
            let mut size = 0u64;
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|e| format!("GET {url}: {e}"))?
            {
                size += chunk.len() as u64;
                if size > pin.size {
                    break;
                }
                hash.update(&chunk);
                file.write_all(&chunk)
                    .map_err(|e| format!("{}: {e}", temp.display()))?;
            }
            let digest = hex(&hash.finalize());
            if size != pin.size || digest != pin.sha256 {
                return Err(format!(
                    "{url} does not match {} (size {size}, sha256 {digest})",
                    pin.path
                ));
            }
            fs::set_permissions(temp, fs::Permissions::from_mode(0o644)).map_err(|e| e.to_string())
        }
        .await;
        match result {
            Ok(()) => return Ok(()),
            Err(e) => last = e,
        }
        if attempt < ATTEMPTS {
            tokio::time::sleep(Duration::from_secs(u64::from(attempt) * 2)).await;
        }
    }
    Err(last)
}

async fn sync(opts: &Opts) -> Result<Outcome, String> {
    let manifest: Value = fs::read_to_string(&opts.manifest)
        .map_err(|e| format!("{}: {e}", opts.manifest.display()))
        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))?;
    let files = pinned_files(&manifest)?;
    let tag = manifest["crag_debian13_release"]["tag"]
        .as_str()
        .unwrap_or("")
        .to_owned();
    if files.is_empty() {
        return if opts.if_pinned {
            Ok(Outcome::NotPinned)
        } else {
            Err("crag_debian13_release is not pinned in payload manifest".into())
        };
    }
    let mut stale = Vec::new();
    for pin in &files {
        if !file_matches(&opts.dest.join(&pin.path), pin)? {
            stale.push(pin);
        }
    }
    if opts.check {
        return Ok(if stale.is_empty() {
            Outcome::Ok {
                tag,
                files: files.len(),
            }
        } else {
            Outcome::Mismatch {
                tag,
                paths: stale.iter().map(|p| p.path.clone()).collect(),
            }
        });
    }
    let base = match &opts.base {
        Some(base) => base.trim_end_matches('/').to_owned(),
        None => format!(
            "https://github.com/{}/releases/download",
            text(&manifest, "repo")
        ),
    };
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .timeout(DOWNLOAD_TIMEOUT)
        .build()
        .map_err(|e| e.to_string())?;
    // Every file is downloaded and verified before the first one is replaced.
    let mut staged = Vec::new();
    for pin in stale {
        let target = opts.dest.join(&pin.path);
        let dir = target.parent().ok_or("asset without a directory")?;
        fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
        let next = Staged {
            temp: dir.join(format!(".{}.part-{}", pin.asset, std::process::id())),
            target,
        };
        let url = format!("{base}/{}/{}", pin.release, pin.asset);
        download(&http, &url, pin, &next.temp).await?;
        staged.push(next);
    }
    for file in &staged {
        fs::rename(&file.temp, &file.target)
            .map_err(|e| format!("{}: {e}", file.target.display()))?;
    }
    Ok(Outcome::Ready {
        tag,
        files: files.len(),
    })
}

fn parse(args: &[String], env: impl Fn(&str) -> Option<String>) -> Result<Option<Opts>, String> {
    let set = |key: &str| env(key).filter(|v| !v.trim().is_empty());
    let mut dest = None;
    let mut manifest = None;
    let (mut check, mut if_pinned) = (false, false);
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => return Ok(None),
            "--check" => check = true,
            "--if-pinned" => if_pinned = true,
            a => match a.split_once('=') {
                Some(("--dest", v)) if !v.is_empty() => dest = Some(PathBuf::from(v)),
                Some(("--manifest", v)) if !v.is_empty() => manifest = Some(PathBuf::from(v)),
                _ => return Err(format!("Unknown option: {a}")),
            },
        }
    }
    let dest = dest.unwrap_or_else(|| {
        PathBuf::from(set("KIN_PROJECT_ROOT").unwrap_or_else(|| "/opt/vm2api".into()))
    });
    Ok(Some(Opts {
        manifest: manifest.unwrap_or_else(|| dest.join("deploy/payload.json")),
        dest,
        check,
        if_pinned,
        base: set("VM2API_PAYLOAD_BASE_URL"),
    }))
}

pub fn run(args: &[String]) -> i32 {
    let opts = match parse(args, |key| std::env::var(key).ok()) {
        Ok(Some(opts)) => opts,
        Ok(None) => {
            println!("{USAGE}");
            return 0;
        }
        Err(error) => {
            eprintln!("[crag-os-sync] {error}\n{USAGE}");
            return 64;
        }
    };
    let outcome = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())
        .and_then(|rt| rt.block_on(sync(&opts)));
    match outcome {
        Ok(Outcome::NotPinned) => {
            println!("crag_debian13_release is not pinned in payload manifest; skipping");
            0
        }
        Ok(Outcome::Ok { tag, files }) => {
            println!("payload ok ({tag}, {files} files)");
            0
        }
        Ok(Outcome::Ready { tag, files }) => {
            println!("payload ready ({tag}, {files} files)");
            0
        }
        Ok(Outcome::Mismatch { tag, paths }) => {
            eprintln!("payload mismatch ({tag}): {}", paths.join(", "));
            1
        }
        Err(error) => {
            eprintln!("[crag-os-sync] {error}");
            1
        }
    }
}

#[cfg(test)]
mod tests;
