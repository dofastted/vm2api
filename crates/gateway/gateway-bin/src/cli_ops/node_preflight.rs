//! `kin-gateway node-preflight`: an image without Node cannot honour a setting that asks for it.
//! The upgrade scripts run this inside such a target image (one carrying
//! `/opt/vm2api/image-bin/node-free`), with that container's environment, while the old control
//! plane is still serving. Images that ship Node have no such file and are never asked.

#[cfg(test)]
mod tests;

use crate::config::resolve_dataplane;

const USAGE: &str = "\
Usage: kin-gateway node-preflight

Exit 78 and list the settings when the environment still asks for Node.
";

/// `EX_CONFIG`: the upgrade scripts stop only on this code.
const BLOCKED: i32 = 78;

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
    if !resolve_dataplane(mode.as_deref(), platforms.as_deref())
        .1
        .all_enabled()
    {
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

pub fn run(args: &[String]) -> i32 {
    match args.first().map(String::as_str) {
        None => {}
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
