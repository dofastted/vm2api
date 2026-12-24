//! `kin-gateway node-preflight`: an image without Node cannot honour a setting that asks for it.
//! The upgrade scripts run this inside such a target image (one carrying
//! `/opt/vm2api/image-bin/node-free`), with that container's environment, while the old control
//! plane is still serving. Images that ship Node have no such file and are never asked.

#[cfg(test)]
mod tests;

const USAGE: &str = "\
Usage: kin-gateway node-preflight [--startup]

Exit 78 and list the settings when the environment still asks for Node. `--startup` is for the
container entrypoint: it prints how to recover a controller that is already on this image.
";

/// `EX_CONFIG`: the upgrade scripts stop only on this code.
pub const BLOCKED: i32 = 78;

/// The last release that ships Node, for the way back printed at startup.
pub const LAST_NODE_RELEASE: &str = "v2.0.253";

/// Whether `KIN_RUST_DATAPLANE_PLATFORMS` / `KIN_RUST_DATAPLANE_MODE` still put every platform on
/// Rust. A platform list wins over the mode; with neither set the default is every platform.
fn every_platform_on_rust(mode: Option<&str>, platforms: Option<&str>) -> bool {
    let word = |v: Option<&str>| v.unwrap_or("").trim().to_ascii_lowercase();
    let platforms = word(platforms);
    if platforms.is_empty() {
        return matches!(word(mode).as_str(), "" | "all" | "*");
    }
    let listed: Vec<&str> = platforms.split(',').map(str::trim).collect();
    let has = |names: &[&str]| listed.iter().any(|name| names.contains(name));
    has(&["all", "*"])
        || (has(&["anthropic", "claude", "cc"])
            && has(&["codex", "openai"])
            && has(&["gemini", "google"])
            && has(&["api", "api_direct", "direct"]))
}

/// The settings that ask for Node, as `NAME=value`. Values that mean the Rust default pass.
pub fn node_settings<I: IntoIterator<Item = (String, String)>>(vars: I) -> Vec<String> {
    let mut found = Vec::new();
    let (mut mode, mut platforms) = (None, None);
    for (key, value) in vars {
        let word = value.trim().to_ascii_lowercase();
        let asks = match key.as_str() {
            "KIN_LEGACY_NODE" => matches!(word.as_str(), "1" | "true" | "yes"),
            "KIN_GATEWAY_ENABLED" => matches!(word.as_str(), "0" | "false" | "no"),
            "KIN_CONTROL_PLANE" | "KIN_SCHEDULER_TOPOLOGY_OWNER" => word == "node",
            "KIN_RUST_DATAPLANE_MODE" => {
                mode = Some(value);
                continue;
            }
            "KIN_RUST_DATAPLANE_PLATFORMS" => {
                platforms = Some(value);
                continue;
            }
            name => name.starts_with("KIN_ROUTE_OWNER_") && word == "node",
        };
        if asks {
            found.push(format!("{key}={}", value.trim()));
        }
    }
    // A platform left out of the Rust dataplane is served by Node.
    if !every_platform_on_rust(mode.as_deref(), platforms.as_deref()) {
        let explicit = platforms.filter(|p| !p.trim().is_empty());
        match (explicit, mode) {
            (Some(p), _) => found.push(format!("KIN_RUST_DATAPLANE_PLATFORMS={}", p.trim())),
            (None, Some(m)) => found.push(format!("KIN_RUST_DATAPLANE_MODE={}", m.trim())),
            (None, None) => {}
        }
    }
    found.sort();
    found
}

/// What the gateway prints instead of starting when the environment still asks for Node.
pub fn startup_refusal<I: IntoIterator<Item = (String, String)>>(vars: I) -> Option<String> {
    let found = node_settings(vars);
    if found.is_empty() {
        return None;
    }
    Some(format!(
        "vm2api: 这个版本已不含 Node，下面的设置仍要求走 Node，网关没有启动：
  {}
改法：从部署目录的 .env 和 compose 覆盖文件里删掉这些项，然后在部署目录重建控制面：
  单容器：docker compose up -d --no-deps --force-recreate vm2api
  蓝绿：  bash deploy/bluegreen/bg-deploy.sh --restart
要先退回带 Node 的旧版：把 .env 的 VM2API_IMAGE_TAG 改为 {LAST_NODE_RELEASE}（ARM64 加 -arm64），再执行同一条重建命令。",
        found.join("\n  ")
    ))
}

pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        None => {}
        Some("--startup") => {
            return match startup_refusal(std::env::vars()) {
                Some(message) => {
                    eprintln!("{message}");
                    BLOCKED
                }
                None => 0,
            };
        }
        Some("-h" | "--help") => {
            print!("{USAGE}");
            return 0;
        }
        Some(other) => {
            eprintln!("Unknown option: {other}");
            return 64;
        }
    }
    let found = node_settings(std::env::vars());
    if found.is_empty() {
        return 0;
    }
    eprintln!(
        "目标版本已不含 Node，下面的设置仍要求走 Node，升级已中止，旧控制面没有停止：\n  {}\n\
         改法：从 .env 和 compose 覆盖文件里删掉这些项，然后重新升级。",
        found.join("\n  ")
    );
    BLOCKED
}
