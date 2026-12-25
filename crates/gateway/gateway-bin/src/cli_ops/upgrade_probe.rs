//! `kin-gateway upgrade-probe`: the check `scripts/panel-upgrade.sh` runs before and after it
//! swaps the control-plane container, the port of the `probe` script it inlined.
//!
//! It asks through the HTTP server so a protocol or authentication regression shows up too.
//! Busy kernels may have no idle slot; process health still has to survive the update.

use std::time::{Duration, Instant};

use reqwest::header::RETRY_AFTER;
use serde_json::Value;
use vm2_slot::env::SlotEnv;

use super::panel_client::Gateway;

const USAGE: &str = "\
Usage: kin-gateway upgrade-probe snapshot <tag>
       kin-gateway upgrade-probe verify <tag> <baseline>

snapshot prints the running slots whose kernel is healthy as a JSON array.
verify fails unless the panel reports <tag> and every slot of <baseline> is still healthy.
Run it inside the control-plane container.
";

/// Read besides the slot keys. `KIN_AUTO_SYNC_BASE` is left out on purpose: the probe must
/// verify the container it runs in.
const ENV_KEYS: [&str; 5] = [
    "HOST",
    "PORT",
    "VM2API_API_KEY",
    "KIN_API_KEY",
    "KIN_RATE_REFILL",
];

const RETRY_LIMIT: Duration = Duration::from_secs(30);

pub fn run(args: &[String]) -> i32 {
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{USAGE}");
        return 0;
    }
    let words: Vec<&str> = args.iter().map(String::as_str).collect();
    let mode = match words.as_slice() {
        ["snapshot", _] => Mode::Snapshot,
        ["verify", tag, baseline] => Mode::Verify { tag, baseline },
        _ => {
            eprint!("{USAGE}");
            return 64;
        }
    };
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
    match runtime.block_on(probe(&process_env(), mode)) {
        Ok(healthy) => {
            if let Some(healthy) = healthy {
                println!("{}", Value::from(healthy));
            }
            0
        }
        Err(e) => {
            eprintln!("{e}");
            1
        }
    }
}

fn process_env() -> SlotEnv {
    ENV_KEYS
        .into_iter()
        .fold(SlotEnv::from_process(), |env, key| {
            match std::env::var(key) {
                Ok(value) => env.with(key, &value),
                Err(_) => env,
            }
        })
}

#[derive(Clone, Copy)]
enum Mode<'a> {
    Snapshot,
    Verify { tag: &'a str, baseline: &'a str },
}

/// Spaces panel reads to the key's refill rate and waits out a 429.
struct Reader {
    gateway: Gateway,
    interval: Duration,
    next: Instant,
}

impl Reader {
    fn new(env: &SlotEnv) -> Result<Self, String> {
        let refill: f64 = env.trimmed("KIN_RATE_REFILL").parse().unwrap_or(1.0);
        let millis = if refill.is_finite() && refill > 0.0 {
            (1000.0 / refill).ceil().min(30_000.0)
        } else {
            1000.0
        };
        Ok(Self {
            gateway: Gateway::new(env)?,
            interval: Duration::from_millis(millis as u64),
            next: Instant::now(),
        })
    }

    /// The `data` of a panel read (the body itself where there is none).
    async fn json(&mut self, path: &str) -> Result<Value, String> {
        let mut attempt = 0;
        loop {
            tokio::time::sleep(self.next.saturating_duration_since(Instant::now())).await;
            self.next = Instant::now() + self.interval;
            let response = self
                .gateway
                .read(path, Duration::from_secs(12))
                .await
                .map_err(|e| format!("{path}: {e}"))?;
            let status = response.status().as_u16();
            if response.status().is_success() {
                let mut body: Value = response.json().await.map_err(|e| format!("{path}: {e}"))?;
                return Ok(match body.get_mut("data") {
                    Some(data) if !data.is_null() => data.take(),
                    _ => body,
                });
            }
            if status != 429 || attempt >= 3 {
                return Err(format!("{path}: HTTP {status}"));
            }
            let asked = response
                .headers()
                .get(RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.trim().parse().ok())
                .map_or(Duration::ZERO, Duration::from_secs);
            let delay = asked
                .max(self.interval)
                .max(Duration::from_secs(2 << attempt));
            if delay > RETRY_LIMIT {
                return Err(format!(
                    "{path}: HTTP 429; Retry-After exceeds the 30s probe retry limit"
                ));
            }
            eprintln!("{path}: HTTP 429; retrying in {}ms", delay.as_millis());
            self.next = Instant::now() + delay;
            attempt += 1;
        }
    }

    async fn slot_healthy(&mut self, id: &str) -> Result<bool, String> {
        let id: String = url::form_urlencoded::byte_serialize(id.as_bytes()).collect();
        let detail = self.json(&format!("/api/panel/vms/{id}")).await?;
        Ok(kernel_healthy(&detail))
    }
}

fn kernel_healthy(detail: &Value) -> bool {
    let kernel = &detail["kernel"];
    ["codex_health", "rust_health", "go_health"]
        .iter()
        .map(|k| &kernel[*k])
        .find(|health| health.is_object())
        .is_some_and(|health| {
            health["status"] == 200 && health["process_up"] != false && health["healthy"] != false
        })
}

/// `Some(healthy slot ids)` for a snapshot.
async fn probe(env: &SlotEnv, mode: Mode<'_>) -> Result<Option<Vec<String>>, String> {
    let mut reader = Reader::new(env)?;
    match mode {
        Mode::Snapshot => {
            let list = reader.json("/api/panel/vms").await?;
            let vms = list
                .as_array()
                .or_else(|| list["items"].as_array())
                .ok_or("Invalid slot list")?;
            let mut healthy = Vec::new();
            for vm in vms.iter().filter(|vm| vm["status"] == "running") {
                let id = vm["id"].as_str().ok_or("Invalid slot list")?;
                if reader.slot_healthy(id).await? {
                    healthy.push(id.to_owned());
                }
            }
            Ok(Some(healthy))
        }
        Mode::Verify { tag, baseline } => {
            match reader.gateway.health(Duration::from_secs(4)).await {
                Ok(200..=299) => {}
                Ok(status) => return Err(format!("Backend health: HTTP {status}")),
                Err(e) => return Err(format!("Backend health: {e}")),
            }
            let version = reader.json("/api/panel/version").await?;
            if version["current_tag"] != tag {
                let current = version["current_tag"].as_str().unwrap_or("unknown");
                return Err(format!("Backend still at {current}"));
            }
            let ids: Vec<String> = serde_json::from_str(baseline)
                .map_err(|_| "Invalid baseline slot list".to_owned())?;
            for id in ids {
                if !reader.slot_healthy(&id).await? {
                    return Err(format!(
                        "Previously healthy slot {id} failed kernel verification"
                    ));
                }
            }
            Ok(None)
        }
    }
}

#[cfg(test)]
mod tests;
