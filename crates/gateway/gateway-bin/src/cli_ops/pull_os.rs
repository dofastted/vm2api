//! Native port of `docker/kin-os/build.mjs`.
//!
//! Prewarms or builds guest OS images from the shared `vm2_slot::naming` OS catalog without
//! invoking Node during container boot.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use vm2_slot::env::SlotEnv;
use vm2_slot::naming::{OS_ORDER, image_for_kernel, os_spec};

pub fn run(args: &[String]) -> i32 {
    let force = args.iter().any(|a| a == "--force");
    let pull_only = args.iter().any(|a| a == "--pull-only");
    let pull = pull_only || args.iter().any(|a| a == "--pull");
    let only: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|a| !a.starts_with("--"))
        .collect();

    let env = SlotEnv::from_process();
    let kin_os_root = resolve_kin_os_root();

    for kernel in OS_ORDER {
        let Some(meta) = os_spec(kernel) else {
            continue;
        };
        if !only.is_empty()
            && !only
                .iter()
                .any(|arg| kernel.contains(arg) || meta.dir.contains(arg) || meta.family == *arg)
        {
            continue;
        }
        let image = image_for_kernel(kernel, &env);
        // Tags are mutable: --pull refreshes an existing image so guest fixes reach cached hosts.
        if pull && docker_pull(&image) {
            continue;
        }
        if !force && image_exists(&image) {
            println!("vm2api: keep existing {image}");
            continue;
        }
        if pull_only {
            eprintln!("vm2api: {image} not pulled; will build on first slot start");
            continue;
        }
        let context_dir = kin_os_root.join(meta.dir);
        let code = docker_build(&image, &context_dir);
        if code != 0 {
            return code;
        }
    }
    0
}

fn resolve_kin_os_root() -> PathBuf {
    if let Ok(root) = std::env::var("KIN_PROJECT_ROOT") {
        let trimmed = root.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed).join("docker/kin-os");
        }
    }
    let default_root = Path::new("/opt/vm2api/docker/kin-os");
    if default_root.is_dir() {
        return default_root.to_path_buf();
    }
    if let Ok(cwd) = std::env::current_dir() {
        let local = cwd.join("docker/kin-os");
        if local.is_dir() {
            return local;
        }
    }
    default_root.to_path_buf()
}

fn image_exists(tag: &str) -> bool {
    Command::new("docker")
        .args(["image", "inspect", tag])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn docker_pull(image: &str) -> bool {
    Command::new("docker")
        .args(["pull", image])
        .status()
        .is_ok_and(|s| s.success())
}

fn docker_build(image: &str, context_dir: &Path) -> i32 {
    match Command::new("docker")
        .args(["build", "-t", image])
        .arg(context_dir)
        .status()
    {
        Ok(status) if status.success() => 0,
        Ok(status) => status.code().unwrap_or(1),
        Err(_) => 1,
    }
}
