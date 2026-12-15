//! `reconcileClaudeClientCredentials` (transport/go-worker-client.mjs:2930-3013) — the credential
//! step before a terminal opens (`prepareClaudeClientCredentials`, :3021) and of `/sync`
//! (`syncClaudeClientCredentials`, :3016): check the panel's credential, strip the email keys,
//! keep `.credentials.json` a link onto it, refresh a due OAuth grant through the slot, then
//! project the panel's copy one way down to the slot.
//!
//! Every write is the single writer's: the file steps run under the slot's credential turn
//! ([`ClientSyncHooks::file_turn`], `RefreshCoordinator::with_slot_turn` in vm2d) and the refresh
//! is `RefreshCoordinator::ensure` ([`ClientSyncHooks::refresh`]). Node holds one lock around the
//! whole function; here the turn is released around the refresh because `ensure` takes it itself.

use std::future::Future;
use std::path::Path;
use std::pin::Pin;

use serde_json::{Value, json};

use crate::credfile;
use crate::js::truthy;
use crate::mode;
use crate::revocation;

pub type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// A step under the slot's credential turn.
pub type TurnStep<'a> = Box<dyn FnOnce() -> Value + Send + 'a>;

/// What the reconcile needs from its caller.
pub trait ClientSyncHooks: Send + Sync {
    /// Run `step` under the slot's credential turn.
    fn file_turn<'a>(&'a self, step: TurnStep<'a>) -> BoxFut<'a, Value>;
    /// `refreshInSlot(exec, 'refresh', { force: false })` → `{ ok, body: { refreshed, error } }`;
    /// `Err` = it threw.
    fn refresh<'a>(&'a self) -> BoxFut<'a, Result<Value, ()>>;
    /// `projectToSlot()`: `host.syncCredentials(vm, slotDir)` and, on a cluster node, the remote
    /// `.credentials.json` link; `Err` = it threw / the link failed.
    fn project<'a>(&'a self) -> BoxFut<'a, Result<(), ()>>;
    /// `Date.now()`.
    fn now_ms(&self) -> f64;
}

/// `clientCredentialRequired()`.
pub fn client_credential_required() -> Value {
    json!({ "ok": false, "status": 409, "error": { "code": "credential_required", "message": "请先在面板导入凭证" } })
}

/// `staleClientCredential(result)`.
pub fn stale_client_credential(result: Option<&Value>) -> Value {
    let code = revocation::refresh_error_code_of(result.unwrap_or(&Value::Null));
    let refresh_code = [
        "invalid_grant",
        "invalid_refresh_token",
        "refresh_token_missing",
        "oauth_revoked",
    ]
    .contains(&code.as_str())
    .then_some(code);
    let mut error = json!({ "code": "client_credential_stale" });
    if let Some(c) = &refresh_code {
        error["refresh_code"] = json!(c);
    }
    error["message"] = json!(if refresh_code.is_some() {
        "客户端凭证无法刷新，请在面板更新凭证"
    } else {
        "客户端凭证未能刷新，请检查 VM 连接后重试"
    });
    json!({
        "ok": false,
        "status": if refresh_code.is_some() { 409 } else { 502 },
        "refreshed": false,
        "refresh_class": if refresh_code.is_some() { "fatal" } else { "retryable" },
        "error": error,
    })
}

fn sync_failed() -> Value {
    json!({ "ok": false, "status": 502, "error": {
        "code": "client_credential_sync_failed",
        "message": "客户端凭证同步失败，请检查 VM 连接后重试同步；无需重新换票",
    } })
}

/// oauth-credentials.mjs `hasAccessPresence`.
pub fn has_access_presence(c: &Value) -> bool {
    [
        "has_access",
        "has_api_key",
        "access_token",
        "accessToken",
        "api_key",
        "apiKey",
    ]
    .iter()
    .any(|k| truthy(c.get(*k)))
}

/// oauth-credentials.mjs `hasRefreshPresence`.
pub fn has_refresh_presence(c: &Value) -> bool {
    ["has_refresh", "refresh_token", "refreshToken"]
        .iter()
        .any(|k| truthy(c.get(*k)))
}

/// `stripWorkerCredentialEmail(home)` + `repairLocalLink()` (`false` = the link failed).
fn strip_and_link(home: &Path) -> bool {
    credfile::strip_worker_credential_email(home, None);
    link(home)
}

fn link(home: &Path) -> bool {
    credfile::ensure_official_credential_link(
        home,
        credfile::slot_uid_gid_from_home_dir(home),
        false,
        credfile::AdoptOfficial::No,
    )
    .linked
}

/// `reconcileClaudeClientCredentials(exec, { refreshInSlot })` for the slot home `home`
/// (`refresh_in_slot`: `prepareClaudeClientCredentials` passes `runSlotOauth`; `/sync` none).
pub async fn reconcile_client_credentials(
    home: Option<&Path>,
    refresh_in_slot: bool,
    hooks: &dyn ClientSyncHooks,
) -> Value {
    let Some(home) = home.filter(|h| !h.as_os_str().is_empty()) else {
        return client_credential_required();
    };
    let home = home.to_path_buf();
    // Phase 1 (one turn): read, presence checks, strip, link.
    let h1 = home.clone();
    let first = hooks
        .file_turn(Box::new(move || {
            let credential = credfile::read_worker_credential_file(&h1);
            let c = credential.clone().unwrap_or_else(|| json!({}));
            let mode_raw = crate::js::str_or_empty(crate::js::or(&[c.get("type"), c.get("mode")]));
            let refreshable = mode::can_refresh_credential(&mode_raw);
            let has_access = has_access_presence(&c);
            let has_refresh = has_refresh_presence(&c);
            if !has_access && !(refresh_in_slot && refreshable && has_refresh) {
                return json!({ "done": client_credential_required() });
            }
            if !strip_and_link(&h1) {
                return json!({ "done": sync_failed() });
            }
            json!({ "credential": credential, "mode": mode_raw, "refreshable": refreshable,
                    "has_access": has_access, "has_refresh": has_refresh,
                    "live": credfile::read_worker_credential_file(&h1) })
        }))
        .await;
    if let Some(done) = first.get("done") {
        return done.clone();
    }
    let credential = first["credential"].clone();
    let now = hooks.now_ms();
    if !refresh_in_slot {
        if hooks.project().await.is_err() {
            return sync_failed();
        }
        let shown = if first["live"].is_null() {
            &credential
        } else {
            &first["live"]
        };
        let mut out = json!({ "ok": true, "synced": true });
        if !shown.is_null() {
            out["credential"] = revocation::credential_summary(shown, now);
        }
        return out;
    }
    let mut live = if first["live"].is_null() {
        credential.clone()
    } else {
        first["live"].clone()
    };
    let refreshable = first["refreshable"] == true;
    let has_access = first["has_access"] == true;
    let has_refresh = first["has_refresh"] == true;
    let mode_raw = first["mode"].as_str().unwrap_or("").to_owned();
    let mut refreshed = false;
    if refreshable
        && (!has_access
            || revocation::needs_refresh(live.get("expires_at"), now, revocation::REFRESH_SKEW_MS))
    {
        if !has_refresh {
            return stale_client_credential(Some(
                &json!({ "error": { "code": "refresh_token_missing" } }),
            ));
        }
        let Ok(result) = hooks.refresh().await else {
            return stale_client_credential(None);
        };
        if result.get("ok") != Some(&Value::Bool(true)) {
            let err = result.pointer("/body/error").cloned();
            return stale_client_credential(Some(&match err {
                Some(e) => json!({ "error": e }),
                None => json!({}),
            }));
        }
        let h2 = home.clone();
        let now2 = hooks.now_ms();
        let second = hooks
            .file_turn(Box::new(move || {
                credfile::strip_worker_credential_email(&h2, None);
                let live = credfile::read_worker_credential_file(&h2);
                match live {
                    Some(l)
                        if has_access_presence(&l)
                            && !revocation::needs_refresh(
                                l.get("expires_at"),
                                now2,
                                revocation::REFRESH_SKEW_MS,
                            ) =>
                    {
                        if !link(&h2) {
                            return json!({ "done": sync_failed() });
                        }
                        json!({ "live": l })
                    }
                    _ => json!({ "done": stale_client_credential(None) }),
                }
            }))
            .await;
        if let Some(done) = second.get("done") {
            return done.clone();
        }
        live = second["live"].clone();
        refreshed = truthy(result.pointer("/body/refreshed"));
    } else if !refreshable && !mode::is_api_key_mode(&mode_raw) {
        let expiry = credfile::expires_at_to_ms(live.get("expires_at"));
        if expiry != 0.0 && !expiry.is_nan() && expiry <= now {
            return stale_client_credential(Some(
                &json!({ "error": { "code": "refresh_token_missing" } }),
            ));
        }
    }
    if hooks.project().await.is_err() {
        return sync_failed();
    }
    json!({
        "ok": true,
        "status": 200,
        "synced": true,
        "refreshed": refreshed,
        "refresh_class": if refreshed { "rotated" } else { "already_fresh" },
        "credential": revocation::credential_summary(&live, now),
    })
}
