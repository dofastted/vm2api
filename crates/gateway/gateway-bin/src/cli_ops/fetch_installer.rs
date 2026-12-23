//! `kin-gateway fetch-installer <url>`: print the release's `deploy/install.sh`.
//! `scripts/panel-upgrade.sh` up to v2.0.253 downloads it with `node -e` inside the new image and
//! redirects stdout over the host copy; `scripts/node-shim.sh` sends that call here.

#[cfg(test)]
mod tests;

use std::io::Write as _;
use std::time::Duration;

const USAGE: &str = "\
Usage: kin-gateway fetch-installer <url>

Print the installer at <url>. Fails, printing nothing, unless the download is a bash script.
";

pub fn run(args: &[String]) -> i32 {
    let [url] = args else {
        eprint!("{USAGE}");
        return 64;
    };
    if matches!(url.as_str(), "-h" | "--help") {
        print!("{USAGE}");
        return 0;
    }
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    match runtime.block_on(fetch(url)) {
        Ok(body) => match std::io::stdout().write_all(&body) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("{e}");
                1
            }
        },
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

async fn fetch(url: &str) -> Result<Vec<u8>, String> {
    let response = reqwest::Client::builder()
        .timeout(Duration::from_secs(60))
        .build()
        .map_err(|e| e.to_string())?
        .get(url)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = response.status();
    let body = response.bytes().await.map_err(|e| e.to_string())?;
    if !status.is_success() || !body.starts_with(b"#!/usr/bin/env bash") {
        return Err(format!("not an installer script: HTTP {status}"));
    }
    Ok(body.to_vec())
}
