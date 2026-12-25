//! Post-upgrade refresh of exit helpers that run an older program: the Go one, or an earlier
//! build of the Rust one.
//!
//! A helper outlives the control plane, so an upgrade alone leaves the old process serving until
//! something rebuilds it. One exit at a time: check whether it carries traffic now, rebuild it
//! from its current settings, wait until it carries traffic again, and only then go on. A
//! failure stops the pass so the remaining exits keep the helper they have. A helper that already
//! runs the current program is not touched.

use super::VmEgress;
use crate::BoxFut;
use serde_json::{Value, json};
use std::io;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use vm2_slot::egress::config::translate_proxy_row_metadata;
use vm2_slot::egress::helper::egress_fingerprint;
use vm2_slot::jscompat_local::json::{JsObject, JsValue};

/// Present in every Go executable (`runtime/debug` build info), in no Rust one. The file name
/// says nothing: the Rust program may ship as `kin-egress`.
pub const GO_MARKER: &str = "Go buildinf:";

/// Run inside a helper container with [`GO_MARKER`] as `$1`; [`Program::from_probe`] reads it.
pub const PROBE: &str = "sha256sum /proc/1/exe || exit 3; grep -qaF \"$1\" /proc/1/exe; echo $?";

/// How long the check before the switch, and all checks after it together, may take. The helper
/// gives each DNS upstream 4 s before trying the next, so this covers a working exit whose first
/// upstreams are blackholed.
pub const FORWARD_TIMEOUT: Duration = Duration::from_secs(30);
/// Pause between the checks after a switch.
const RETRY_PAUSE: Duration = Duration::from_secs(1);

/// What an exit program is, read from its bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Program {
    pub go: bool,
    /// [`egress_fingerprint`] of the bytes.
    pub fingerprint: String,
}

impl Program {
    pub fn of(bytes: &[u8]) -> Self {
        let marker = GO_MARKER.as_bytes();
        Self {
            go: bytes.windows(marker.len()).any(|w| w == marker),
            fingerprint: egress_fingerprint(bytes),
        }
    }

    /// The answer of [`PROBE`]: the `sha256sum` line, then grep's exit code for the marker.
    pub fn from_probe(out: &str) -> Option<Self> {
        let mut lines = out.lines();
        let sum = lines.next()?.split_whitespace().next()?;
        if sum.len() != 64 || !sum.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        let go = match lines.next()?.trim() {
            "0" => true,
            "1" => false,
            _ => return None,
        };
        Some(Self {
            go,
            fingerprint: sum[..16].to_owned(),
        })
    }
}

/// One `A` query over TCP to the helper's DNS listener. The helper resolves it through the
/// bound exit, so an answer proves the exit forwards, not only that the port is open.
pub async fn dns_forwards(listen_dns: &str, name: &str, limit: Duration) -> Result<(), String> {
    let mut query = vec![0x4b, 0x49, 0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0];
    for label in name.split('.') {
        query.push(u8::try_from(label.len()).map_err(|_| "dns_name_too_long".to_owned())?);
        query.extend_from_slice(label.as_bytes());
    }
    query.extend_from_slice(&[0, 0, 1, 0, 1]);
    let exchange = async {
        // The DNS listener can come up just after the TCP one. A refused connection never
        // reaches the helper, so waiting here costs nothing.
        let mut stream = loop {
            match tokio::net::TcpStream::connect(listen_dns).await {
                Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                other => break other?,
            }
        };
        let len = u16::try_from(query.len()).unwrap_or(u16::MAX);
        stream.write_all(&len.to_be_bytes()).await?;
        stream.write_all(&query).await?;
        let mut len = [0u8; 2];
        stream.read_exact(&mut len).await?;
        let mut reply = vec![0u8; usize::from(u16::from_be_bytes(len))];
        stream.read_exact(&mut reply).await?;
        io::Result::Ok(reply)
    };
    let reply = tokio::time::timeout(limit, exchange)
        .await
        .map_err(|_| format!("no DNS answer within {} s", limit.as_secs()))?
        .map_err(|e| format!("DNS query to {listen_dns} failed: {e}"))?;
    // NOERROR and NXDOMAIN both come from the upstream resolver; the helper answers SERVFAIL
    // itself when it cannot reach one.
    match reply.get(3).map(|b| b & 0x0f) {
        Some(0 | 3) => Ok(()),
        Some(code) => Err(format!("DNS answer rcode {code}")),
        None => Err("short DNS answer".to_owned()),
    }
}

/// The host operations of the pass (the running executor in production).
pub trait Helpers: Send + Sync {
    /// The program new helpers start from.
    fn wanted(&self) -> Result<Program, String>;
    /// The program the exit's helper is running, `None` = not running.
    fn running<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<Program>, String>>;
    /// Why the exit must not be rebuilt now: deleted, disabled or blocked.
    fn unavailable<'a>(&'a self, id: &'a str) -> BoxFut<'a, Option<&'static str>>;
    fn forwards<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<(), String>>;
    /// Rebuild from the settings the exit has now; `Some(why)` = left alone on purpose.
    fn rebuild<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<String>, String>>;
    /// Restart the helper as it is, onto the program now on disk.
    fn restart<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<(), String>>;
}

/// `{ ok, items: [{ proxy_id, result, was?, ms?, forwarding?, running?, error? }] }`. `was` is
/// what ran before: `go`, or `rust` for an earlier Rust build. Results:
/// `replaced` (`ms` = from the rebuild to the first forwarded query; `forwarding: false` = an
/// earlier Rust helper that did not forward before and still does not), `skipped` (deleted,
/// disabled or blocked, not rebuilt), `failed` (also says what is `running` now: `current`, `go`,
/// `rust`, `none` or `unknown`), `not_attempted` (after a failure), `not_forwarding` (a Go helper
/// that was already broken, left alone), `unknown` (could not tell what is running, or what a
/// Rust one should run; left alone),
/// `kept_go` (the configured custom program is a Go one). Exits that run the current program or nothing are not
/// listed. Only a failed switch makes `ok` false: an exit that was broken beforehand must not fail
/// every upgrade.
pub async fn refresh_helpers(helpers: &dyn Helpers, ids: &[String]) -> Value {
    // An upgrade's refresh and a blue/green takeover must not walk the exits side by side.
    static LANE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _lane = LANE.lock().await;
    // Read only once a running helper turns up: an install without one needs no egress program.
    let mut wanted = None;
    let mut items = Vec::new();
    let mut ok = true;
    for id in ids {
        let running = match helpers.running(id).await {
            Ok(Some(program)) => program,
            Ok(None) => continue,
            Err(error) => {
                items.push(json!({ "proxy_id": id, "result": "unknown", "error": error }));
                continue;
            }
        };
        let was = if running.go { "go" } else { "rust" };
        let wanted = match wanted.get_or_insert_with(|| helpers.wanted()) {
            Ok(wanted) => &*wanted,
            // Staying on Go fails the upgrade; a Rust helper is only left as it is.
            Err(error) if running.go => {
                return json!({ "ok": false, "error": error, "items": items });
            }
            Err(error) => {
                items.push(
                    json!({ "proxy_id": id, "result": "unknown", "was": was, "error": error }),
                );
                continue;
            }
        };
        let item = |result: &str| json!({ "proxy_id": id, "result": result, "was": was });
        let because = |result: &str, error: String| {
            let mut item = item(result);
            item["error"] = json!(error);
            item
        };
        if wanted.go {
            if running.go {
                items.push(item("kept_go"));
            }
            continue;
        }
        if running == *wanted {
            continue;
        }
        if let Some(why) = helpers.unavailable(id).await {
            items.push(because("skipped", why.to_owned()));
            continue;
        }
        if !ok {
            items.push(item("not_attempted"));
            continue;
        }
        let before = helpers.forwards(id).await;
        // An earlier Rust helper is rebuilt even when broken: it can stay stuck after a 407.
        if let (true, Err(error)) = (running.go, &before) {
            items.push(because("not_forwarding", error.clone()));
            continue;
        }
        let started = Instant::now();
        match switch(helpers, id, wanted).await {
            Ok(Switch::Forwards) => {
                let mut item = item("replaced");
                item["ms"] =
                    json!(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
                items.push(item);
            }
            Ok(Switch::Silent(error)) if before.is_err() => {
                let mut item = because("replaced", error);
                item["forwarding"] = json!(false);
                items.push(item);
            }
            Ok(Switch::LeftAlone(why)) => items.push(because("skipped", why)),
            Ok(Switch::Silent(error)) | Err(error) => {
                ok = false;
                let mut item = because("failed", error);
                item["running"] = json!(match helpers.running(id).await {
                    Ok(Some(p)) if p == *wanted => "current",
                    Ok(Some(p)) if p.go => "go",
                    Ok(Some(_)) => "rust",
                    Ok(None) => "none",
                    Err(_) => "unknown",
                });
                items.push(item);
            }
        }
    }
    json!({ "ok": ok, "items": items })
}

/// How a rebuild ended; `Err` = the new program is not running.
enum Switch {
    Forwards,
    /// The new program runs but no check got an answer.
    Silent(String),
    LeftAlone(String),
}

async fn switch(helpers: &dyn Helpers, id: &str, wanted: &Program) -> Result<Switch, String> {
    if let Some(why) = helpers.rebuild(id).await? {
        return Ok(Switch::LeftAlone(why));
    }
    if helpers.running(id).await?.as_ref() != Some(wanted) {
        // The rebuild keeps a container whose label already names the new program, although
        // Docker may have restarted it onto an older file since it was created.
        helpers.restart(id).await?;
        if helpers.running(id).await?.as_ref() != Some(wanted) {
            return Err("the rebuilt helper is not running the new program".to_owned());
        }
    }
    // A single SERVFAIL right after a start must not fail the whole upgrade.
    let deadline = tokio::time::Instant::now() + FORWARD_TIMEOUT;
    let mut last = "no answer".to_owned();
    loop {
        match tokio::time::timeout_at(deadline, helpers.forwards(id)).await {
            Ok(Ok(())) => return Ok(Switch::Forwards),
            Ok(Err(e)) => last = e,
            Err(_) => return Ok(Switch::Silent(last)),
        }
        if tokio::time::Instant::now() + RETRY_PAUSE >= deadline {
            return Ok(Switch::Silent(last));
        }
        tokio::time::sleep(RETRY_PAUSE).await;
    }
}

/// The exit's settings as the pool holds them now: `(row, pool_config)`, `None` = deleted.
pub type CurrentRow<'a> =
    dyn Fn(String) -> BoxFut<'a, (Option<JsObject>, Option<JsObject>)> + Send + Sync + 'a;

/// [`Helpers`] over the exit executor. Every check and rebuild reads the row afresh: an operator
/// may change the address or credentials, or disable the proxy, while a check is waiting.
pub struct ExitHelpers<'a> {
    pub exec: &'a dyn VmEgress,
    pub current: &'a CurrentRow<'a>,
}

/// The Rust helper refuses traffic for a disabled or blocked row, so it cannot be checked.
fn unavailable(row: Option<&JsObject>, config: Option<&JsObject>) -> Option<&'static str> {
    let Some(row) = row else {
        return Some("proxy was deleted");
    };
    if row.get("enabled") == Some(&JsValue::Bool(false)) {
        return Some("proxy is disabled");
    }
    let ipv6 = config.and_then(|c| c.get("ipv6_enabled")) == Some(&JsValue::Bool(true));
    let meta =
        translate_proxy_row_metadata(Some(&JsValue::Object(row.clone())), Some(ipv6), "", "");
    meta.get("policy_blocked")
        .is_some()
        .then_some("proxy is blocked")
}

impl<'a> Helpers for ExitHelpers<'a> {
    fn wanted(&self) -> Result<Program, String> {
        self.exec.wanted_program()
    }
    fn running<'b>(&'b self, id: &'b str) -> BoxFut<'b, Result<Option<Program>, String>> {
        self.exec.running_program(id)
    }
    fn unavailable<'b>(&'b self, id: &'b str) -> BoxFut<'b, Option<&'static str>> {
        Box::pin(async move {
            let (row, config) = (self.current)(id.to_owned()).await;
            unavailable(row.as_ref(), config.as_ref())
        })
    }
    fn forwards<'b>(&'b self, id: &'b str) -> BoxFut<'b, Result<(), String>> {
        Box::pin(async move {
            let (row, config) = (self.current)(id.to_owned()).await;
            if let Some(why) = unavailable(row.as_ref(), config.as_ref()) {
                return Err(why.to_owned());
            }
            self.exec.forwards(id).await
        })
    }
    fn rebuild<'b>(&'b self, id: &'b str) -> BoxFut<'b, Result<Option<String>, String>> {
        Box::pin(async move {
            let (row, config) = (self.current)(id.to_owned()).await;
            if let Some(why) = unavailable(row.as_ref(), config.as_ref()) {
                return Ok(Some(why.to_owned()));
            }
            let row = JsValue::Object(row.unwrap_or_default());
            self.exec.ensure_proxy(&row, config.as_ref()).await?;
            Ok(None)
        })
    }
    fn restart<'b>(&'b self, id: &'b str) -> BoxFut<'b, Result<(), String>> {
        self.exec.restart_helper(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;

    fn program(go: bool, fingerprint: &str) -> Program {
        Program {
            go,
            fingerprint: fingerprint.to_owned(),
        }
    }

    /// Exits not named in `rust`, `old` or `down` run Go.
    #[derive(Default)]
    struct Fake {
        /// Run the program new helpers start from.
        rust: Vec<&'static str>,
        /// Run an earlier Rust program.
        old: Vec<&'static str>,
        down: Vec<&'static str>,
        off: Vec<&'static str>,
        broken_before: Vec<&'static str>,
        broken_after: Vec<&'static str>,
        no_program: bool,
        /// Its first check after the rebuild fails.
        flaky_after: Vec<&'static str>,
        failed_once: Mutex<Vec<String>>,
        rebuilt: Mutex<Vec<String>>,
    }

    impl Helpers for Fake {
        fn wanted(&self) -> Result<Program, String> {
            if self.no_program {
                Err("cannot read the program".to_owned())
            } else {
                Ok(program(false, "new"))
            }
        }
        fn running<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<Program>, String>> {
            Box::pin(async move {
                let has = |set: &[&str]| set.iter().any(|r| *r == id);
                let rebuilt = self.rebuilt.lock().iter().any(|r| r == id);
                Ok(if has(&self.down) {
                    None
                } else if rebuilt || has(&self.rust) {
                    Some(program(false, "new"))
                } else if has(&self.old) {
                    Some(program(false, "old"))
                } else {
                    Some(program(true, "go"))
                })
            })
        }
        fn unavailable<'a>(&'a self, id: &'a str) -> BoxFut<'a, Option<&'static str>> {
            let off = self.off.iter().any(|r| *r == id);
            Box::pin(async move { off.then_some("proxy is disabled") })
        }
        fn forwards<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async move {
                let after = self.rebuilt.lock().iter().any(|r| r == id);
                let broken = self.broken_before.iter().any(|r| *r == id)
                    || (after && self.broken_after.iter().any(|r| *r == id));
                let flaked = after && self.flaky_after.iter().any(|r| *r == id) && {
                    let mut seen = self.failed_once.lock();
                    let first = !seen.iter().any(|r| r == id);
                    seen.push(id.to_owned());
                    first
                };
                if broken || flaked {
                    Err("no answer".to_owned())
                } else {
                    Ok(())
                }
            })
        }
        fn rebuild<'a>(&'a self, id: &'a str) -> BoxFut<'a, Result<Option<String>, String>> {
            self.rebuilt.lock().push(id.to_owned());
            Box::pin(async { Ok(None) })
        }
        fn restart<'a>(&'a self, _id: &'a str) -> BoxFut<'a, Result<(), String>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test(start_paused = true)]
    async fn only_go_helpers_switch_and_the_first_broken_one_stops_the_pass() {
        let fake = Fake {
            rust: vec!["rust"],
            broken_before: vec!["dead"],
            broken_after: vec!["bad"],
            ..Fake::default()
        };
        let ids = ["rust", "dead", "good", "bad", "later"].map(str::to_owned);

        let report = refresh_helpers(&fake, &ids).await;

        assert_eq!(*fake.rebuilt.lock(), ["good", "bad"]);
        assert_eq!(report["ok"], false);
        let results: Vec<(&str, &str)> = report["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["proxy_id"].as_str().unwrap(),
                    i["result"].as_str().unwrap(),
                )
            })
            .collect();
        assert_eq!(
            results,
            [
                ("dead", "not_forwarding"),
                ("good", "replaced"),
                ("bad", "failed"),
                ("later", "not_attempted"),
            ]
        );
    }

    #[tokio::test(start_paused = true)]
    async fn one_failed_check_after_the_rebuild_is_retried() {
        let fake = Fake {
            flaky_after: vec!["px"],
            ..Fake::default()
        };

        let report = refresh_helpers(&fake, &["px".to_owned()]).await;

        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["items"][0]["result"], "replaced", "{report}");
    }

    fn items(report: &Value) -> Vec<(&str, &str, &str)> {
        report["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| {
                (
                    i["proxy_id"].as_str().unwrap(),
                    i["was"].as_str().unwrap_or("-"),
                    i["result"].as_str().unwrap(),
                )
            })
            .collect()
    }

    #[tokio::test]
    async fn an_install_with_no_helper_running_does_not_need_the_new_program() {
        let fake = Fake {
            down: vec!["px"],
            no_program: true,
            ..Fake::default()
        };

        let report = refresh_helpers(&fake, &["px".to_owned()]).await;

        assert_eq!(report["ok"], true, "{report}");
    }

    #[tokio::test]
    async fn an_unreadable_new_program_rebuilds_nothing_and_fails_only_a_go_install() {
        let fake = Fake {
            old: vec!["rust"],
            no_program: true,
            ..Fake::default()
        };

        let report = refresh_helpers(&fake, &["rust".to_owned()]).await;

        assert_eq!(items(&report), [("rust", "rust", "unknown")], "{report}");
        assert_eq!(report["ok"], true, "{report}");

        let report = refresh_helpers(&fake, &["go".to_owned()]).await;

        assert!(fake.rebuilt.lock().is_empty(), "{report}");
        assert_eq!(report["ok"], false, "{report}");
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_rust_helper_running_another_program_is_rebuilt() {
        let fake = Fake {
            rust: vec!["current"],
            old: vec!["stale"],
            ..Fake::default()
        };
        let ids = ["current", "stale"].map(str::to_owned);

        let report = refresh_helpers(&fake, &ids).await;

        assert_eq!(*fake.rebuilt.lock(), ["stale"], "{report}");
        assert_eq!(items(&report), [("stale", "rust", "replaced")]);
        assert_eq!(report["ok"], true, "{report}");
    }

    #[tokio::test(start_paused = true)]
    async fn an_old_rust_helper_that_never_forwarded_does_not_fail_or_stop_the_pass() {
        let fake = Fake {
            old: vec!["stuck", "next"],
            broken_before: vec!["stuck"],
            ..Fake::default()
        };
        let ids = ["stuck", "next"].map(str::to_owned);

        let report = refresh_helpers(&fake, &ids).await;

        assert_eq!(*fake.rebuilt.lock(), ["stuck", "next"], "{report}");
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(report["items"][0]["result"], "replaced", "{report}");
        assert_eq!(report["items"][0]["forwarding"], false, "{report}");
        assert_eq!(report["items"][1]["result"], "replaced", "{report}");
    }

    #[tokio::test(start_paused = true)]
    async fn an_old_rust_helper_that_forwarded_must_forward_afterwards() {
        let fake = Fake {
            old: vec!["bad", "later"],
            broken_after: vec!["bad"],
            ..Fake::default()
        };
        let ids = ["bad", "later"].map(str::to_owned);

        let report = refresh_helpers(&fake, &ids).await;

        assert_eq!(*fake.rebuilt.lock(), ["bad"], "{report}");
        assert_eq!(report["ok"], false, "{report}");
        assert_eq!(
            items(&report),
            [
                ("bad", "rust", "failed"),
                ("later", "rust", "not_attempted")
            ]
        );
        assert_eq!(report["items"][0]["running"], "current", "{report}");
    }

    #[tokio::test(start_paused = true)]
    async fn a_disabled_exit_is_left_alone_whatever_it_runs() {
        let fake = Fake {
            old: vec!["old-off"],
            off: vec!["old-off", "go-off"],
            broken_before: vec!["old-off", "go-off"],
            ..Fake::default()
        };
        let ids = ["old-off", "go-off"].map(str::to_owned);

        let report = refresh_helpers(&fake, &ids).await;

        assert!(fake.rebuilt.lock().is_empty(), "{report}");
        assert_eq!(report["ok"], true, "{report}");
        assert_eq!(
            items(&report),
            [("old-off", "rust", "skipped"), ("go-off", "go", "skipped")]
        );
    }

    #[test]
    fn a_program_is_read_the_same_from_bytes_and_from_the_container_probe() {
        let bytes = b"\x7fELF Go buildinf: rest";
        let program = Program::of(bytes);
        assert!(program.go);
        assert!(!Program::of(b"kin-egress built by rustc").go);
        let sum = format!("{}{}", program.fingerprint, "0".repeat(48));
        assert_eq!(
            Program::from_probe(&format!("{sum}  /proc/1/exe\n0\n")),
            Some(program)
        );
        // grep could not read the program: that is not a Rust helper.
        assert_eq!(
            Program::from_probe(&format!("{sum}  /proc/1/exe\n2\n")),
            None
        );
        assert_eq!(Program::from_probe(""), None);
    }
}
