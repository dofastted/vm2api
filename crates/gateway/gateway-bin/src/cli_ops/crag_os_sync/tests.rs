use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::extract::{Path as UrlPath, State};
use axum::routing::get;
use sha2::{Digest, Sha256};

use super::*;

const DIR: &str = "share/os/crag-debian13";
const NAMES: [&str; 3] = ["kin-kvm-debian-13.erofs", "vmlinuz", "initrd.img"];

fn hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("vm2-crag-os-{tag}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("deploy")).unwrap();
    root
}

/// A manifest pinning `content(name)` for every base asset.
fn pin(root: &Path, content: impl Fn(&str) -> Vec<u8>) {
    let assets: serde_json::Map<String, serde_json::Value> = NAMES
        .iter()
        .map(|name| {
            let bytes = content(name);
            (
                (*name).to_owned(),
                serde_json::json!({ "size": bytes.len(), "sha256": hex(&bytes) }),
            )
        })
        .collect();
    let manifest = serde_json::json!({
        "repo": "o/r",
        "crag_debian13_release": { "tag": "payload-1", "dest_dir": DIR, "assets": assets },
    });
    fs::write(root.join("deploy/payload.json"), manifest.to_string()).unwrap();
}

/// A release host serving `body-<asset>`; counts downloads.
async fn release_host() -> (String, Arc<AtomicUsize>) {
    let hits = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new()
        .route(
            "/payload-1/{asset}",
            get(
                |State(hits): State<Arc<AtomicUsize>>, UrlPath(asset): UrlPath<String>| async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    format!("body-{asset}")
                },
            ),
        )
        .with_state(hits.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, hits)
}

fn opts(root: &Path, base: &str, check: bool) -> Opts {
    Opts {
        dest: root.to_path_buf(),
        manifest: root.join("deploy/payload.json"),
        check,
        if_pinned: false,
        base: Some(base.to_owned()),
    }
}

#[tokio::test]
async fn downloads_what_is_missing_and_leaves_the_rest_alone() {
    let root = root("download");
    pin(&root, |name| format!("body-{name}").into_bytes());
    let (base, hits) = release_host().await;

    assert!(matches!(
        sync(&opts(&root, &base, true)).await,
        Ok(Outcome::Mismatch { .. })
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 0, "--check downloads nothing");

    fs::create_dir_all(root.join(DIR)).unwrap();
    fs::write(root.join(DIR).join("vmlinuz"), "body-vmlinuz").unwrap();
    fs::write(root.join(DIR).join("operator-note"), "keep").unwrap();
    assert!(matches!(
        sync(&opts(&root, &base, false)).await,
        Ok(Outcome::Ready { files: 3, .. })
    ));
    assert_eq!(hits.load(Ordering::SeqCst), 2);
    assert_eq!(
        fs::read_to_string(root.join(DIR).join("initrd.img")).unwrap(),
        "body-initrd.img"
    );
    assert_eq!(
        fs::read_to_string(root.join(DIR).join("operator-note")).unwrap(),
        "keep"
    );
    assert!(matches!(
        sync(&opts(&root, &base, true)).await,
        Ok(Outcome::Ok { .. })
    ));
}

#[tokio::test]
async fn a_download_that_does_not_match_the_pin_replaces_nothing() {
    let root = root("mismatch");
    pin(&root, |name| {
        if name == "initrd.img" {
            b"something else".to_vec()
        } else {
            format!("body-{name}").into_bytes()
        }
    });
    fs::create_dir_all(root.join(DIR)).unwrap();
    fs::write(root.join(DIR).join("vmlinuz"), "previous").unwrap();
    let (base, _hits) = release_host().await;

    let error = sync(&opts(&root, &base, false)).await.unwrap_err();
    assert!(error.contains("initrd.img"), "{error}");
    assert_eq!(
        fs::read_to_string(root.join(DIR).join("vmlinuz")).unwrap(),
        "previous"
    );
    assert!(!root.join(DIR).join("kin-kvm-debian-13.erofs").exists());
    let leftovers: Vec<_> = fs::read_dir(root.join(DIR))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with('.'))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[tokio::test]
async fn an_unpinned_manifest_is_skipped_only_with_if_pinned() {
    let root = root("unpinned");
    fs::write(root.join("deploy/payload.json"), r#"{"repo":"o/r"}"#).unwrap();
    let mut o = opts(&root, "http://127.0.0.1:1", false);
    assert!(sync(&o).await.is_err());
    o.if_pinned = true;
    assert!(matches!(sync(&o).await, Ok(Outcome::NotPinned)));
}

#[test]
fn paths_that_leave_the_project_are_refused() {
    for dir in ["../outside", "share/../../x", ""] {
        let manifest = serde_json::json!({ "crag_debian13_release": {
            "tag": "payload-1", "dest_dir": if dir.is_empty() { "." } else { dir },
            "assets": { "vmlinuz": { "size": 1, "sha256": "0".repeat(64) } },
        }});
        assert!(pinned_files(&manifest).is_err(), "{dir}");
    }
}

/// The manifest this repository ships parses, custom kernel included.
#[test]
fn the_shipped_manifest_parses() {
    let manifest: serde_json::Value =
        serde_json::from_str(include_str!("../../../../../../deploy/payload.json")).unwrap();
    let files = pinned_files(&manifest).unwrap();
    assert!(files.len() >= 3, "{}", files.len());
    assert!(files.iter().all(|f| f.path.starts_with("share/os/")));
}
