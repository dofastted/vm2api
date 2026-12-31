pub mod slot;
pub mod token;

use crate::error::{CragError, CragResult};
use ed25519_dalek::VerifyingKey;
use serde_json::{Map, Value};
use std::path::PathBuf;

pub use token::{HostClaims, LicenseError, RosterEntry, SlotLimit};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageAuthority {
    pub public_key: VerifyingKey,
    pub key_id: String,
    pub issuer_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TargetIds {
    pub payload_key_id: String,
    pub issuer_id: String,
}

pub trait PackageTrust: Send + Sync {
    fn slot_authority(
        &self,
        vm: Option<&Value>,
        prefer_installed: bool,
    ) -> Result<PackageAuthority, LicenseError>;
    fn download_authority(&self) -> Result<PackageAuthority, LicenseError> {
        self.slot_authority(None, false)
    }
    fn package_manifest(&self) -> Option<PathBuf>;
}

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

#[derive(Clone, Debug, Default)]
pub struct ActivateOpts {
    pub seat: Option<u64>,
    pub verified_rights: Option<HostClaims>,
    pub prefer_installed: bool,
    pub candidate_entitlement: Option<String>,
}

pub trait LicenseBackend: Send + Sync {
    fn verify_host_entitlement(
        &self,
        code: &str,
        host_id: &str,
        allow_expired: bool,
        vm: Option<&Value>,
    ) -> Result<HostClaims, LicenseError>;
    fn target_ids(
        &self,
        vm: Option<&Value>,
        prefer_installed: bool,
    ) -> Result<TargetIds, LicenseError>;
    fn get_license(&self, vm: &Value, prefer_installed: bool) -> LicenseView;
    fn prepare_binding(&self, vm: &Value, prefer_installed: bool) -> Result<String, LicenseError>;
    fn activate_binding(
        &self,
        vm: &Value,
        permit: &str,
        opts: &ActivateOpts,
    ) -> Result<LicenseView, LicenseError>;
    fn release_candidate(
        &self,
        vm: &Value,
        host_id: Option<&str>,
        prefer_installed: bool,
    ) -> Result<Option<String>, LicenseError>;
    fn remove_reclaimed_permit(&self, vm: &Value, digest: &str) -> CragResult<bool>;
    /// SHA-256 of the verified package manifest, read twice around the package check (TOCTOU guard).
    fn host_package_digest(&self) -> CragResult<String>;
    fn standard_enrollment(&self, ids: &TargetIds, strict: bool) -> CragResult<Map<String, Value>>;
}

impl From<LicenseError> for CragError {
    fn from(e: LicenseError) -> Self {
        CragError::new(&e.code, e.status).with_message(e.message())
    }
}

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
