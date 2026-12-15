//! Per-slot CRAG licenses (`vm/crag-license.mjs`, `vm/kvm-crag-license.mjs`): token
//! verification ([`token`]), the slot license directory and device keys ([`slot`]), and the
//! seam the host subscription uses ([`LicenseBackend`]).
//!
//! Package trust — which public key / payload key a slot's installed CRAG package carries — is
//! decided by `verifyCragV2Tree` (wrap-cli-runtime.mjs, not part of this package) and enters
//! through [`PackageTrust`].

pub mod slot;
pub mod token;

use crate::error::{CragError, CragResult};
use ed25519_dalek::VerifyingKey;
use serde_json::{Map, Value};
use std::path::PathBuf;

pub use token::{HostClaims, LicenseError, RosterEntry, SlotLimit};

/// `{ publicKey, keyId, issuerId }` of a trusted package (`trust()` in crag-license.mjs).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageAuthority {
    pub public_key: VerifyingKey,
    pub key_id: String,
    pub issuer_id: String,
}

/// `cragTargetIds(projectRoot, vm, opts)`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetIds {
    pub payload_key_id: String,
    pub issuer_id: String,
}

/// Package trust (`slotAuthority` / `trust` / `cragV2PackageRoot`).
pub trait PackageTrust: Send + Sync {
    /// `slotAuthority(projectRoot, vm, preferInstalled)`; `vm = None` = the host target arch.
    fn slot_authority(
        &self,
        vm: Option<&Value>,
        prefer_installed: bool,
    ) -> Result<PackageAuthority, LicenseError>;
    /// `trust(projectRoot)` (the downloaded package, no installed tree).
    fn download_authority(&self) -> Result<PackageAuthority, LicenseError> {
        self.slot_authority(None, false)
    }
    /// `<cragV2PackageRoot(projectRoot)>/manifest.json`, when a package is present.
    fn package_manifest(&self) -> Option<PathBuf>;
}

/// The public `license` object (`getCragLicense(...).license`).
#[derive(Clone, Debug, PartialEq)]
pub struct LicenseView(pub Value);

impl LicenseView {
    pub fn valid(&self) -> bool {
        self.0.get("valid") == Some(&Value::Bool(true))
    }
    pub fn scope(&self) -> Option<&str> {
        self.0.get("scope").and_then(Value::as_str)
    }
    pub fn code(&self) -> Option<&str> {
        self.0.get("code").and_then(Value::as_str)
    }
    pub fn message(&self) -> &str {
        self.0.get("message").and_then(Value::as_str).unwrap_or("")
    }
    pub fn seat(&self) -> Option<u64> {
        self.0.get("seat").and_then(Value::as_u64)
    }
    pub fn expires_at(&self) -> Option<&Value> {
        self.0.get("expires_at")
    }
    /// `publicFailure(vm, error)`.
    pub fn failure(vm_id: &str, code: &str) -> Self {
        let mut m = Map::new();
        m.insert(
            "status".into(),
            token::state_of(code)
                .map(|s| Value::String(s.into()))
                .unwrap_or(Value::Null),
        );
        m.insert("valid".into(), Value::Bool(false));
        m.insert("vm_id".into(), Value::String(vm_id.into()));
        m.insert("code".into(), Value::String(code.into()));
        m.insert("message".into(), Value::String(token::message(code).into()));
        Self(Value::Object(m))
    }
}

/// Options of `activateCragSubscriptionBinding`.
#[derive(Clone, Debug, Default)]
pub struct ActivateOpts {
    pub seat: Option<u64>,
    pub verified_rights: Option<HostClaims>,
    pub prefer_installed: bool,
    pub candidate_entitlement: Option<String>,
}

/// What the host subscription needs from the license layer.
pub trait LicenseBackend: Send + Sync {
    /// `verifyCragHostEntitlement(projectRoot, code, hostId, { allowExpired, vm })`.
    fn verify_host_entitlement(
        &self,
        code: &str,
        host_id: &str,
        allow_expired: bool,
        vm: Option<&Value>,
    ) -> Result<HostClaims, LicenseError>;
    /// `cragTargetIds(projectRoot, vm, { preferInstalled })`.
    fn target_ids(
        &self,
        vm: Option<&Value>,
        prefer_installed: bool,
    ) -> Result<TargetIds, LicenseError>;
    /// `getCragLicense(projectRoot, vm, { preferInstalled }).license`.
    fn get_license(&self, vm: &Value, prefer_installed: bool) -> LicenseView;
    /// `prepareCragSubscriptionBinding(projectRoot, vm, { preferInstalled })` → machine code.
    fn prepare_binding(&self, vm: &Value, prefer_installed: bool) -> Result<String, LicenseError>;
    /// `activateCragSubscriptionBinding(projectRoot, vm, permit, opts)` → license.
    fn activate_binding(
        &self,
        vm: &Value,
        permit: &str,
        opts: &ActivateOpts,
    ) -> Result<LicenseView, LicenseError>;
    /// `readCragSubscriptionReleaseCandidate(projectRoot, vm, hostId, opts)` → permit digest.
    fn release_candidate(
        &self,
        vm: &Value,
        host_id: Option<&str>,
        prefer_installed: bool,
    ) -> Result<Option<String>, LicenseError>;
    /// `removeReclaimedCragPermit(projectRoot, vm, digest)`.
    fn remove_reclaimed_permit(&self, vm: &Value, digest: &str) -> CragResult<bool>;
    /// `hostPackageDigest(projectRoot)`: sha256 of the verified package manifest, read twice
    /// around a package check (`crag_subscription_host_package_unready` otherwise).
    fn host_package_digest(&self) -> CragResult<String>;
    /// `standardEnrollment(projectRoot, ids, strict)`: `deploy/payload.json`'s
    /// `crag_authorization` when it names exactly these ids, else `{}` (strict: refuse).
    fn standard_enrollment(&self, ids: &TargetIds, strict: bool) -> CragResult<Map<String, Value>>;
}

impl From<LicenseError> for CragError {
    fn from(e: LicenseError) -> Self {
        CragError::new(&e.code, e.status).with_message(e.message())
    }
}

/// `cragLicenseDeniedResult(check)`.
pub fn denied_result(code: &str, message: &str) -> Value {
    serde_json::json!({
        "ok": false,
        "status": 403,
        "terminalState": "rejected",
        "upstreamExecutions": 0,
        "committed": false,
        "body": { "type": "error", "error": { "type": "permission_error", "code": code, "message": message } }
    })
}
