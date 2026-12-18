//! Slot identity (plan S2): the generators behind a slot's computer identity,
//! its 3-OS machine profile on the record, and the Gemini unified computer
//! identity — everything that is drawn at random or derived when a slot is
//! created, reset or imported.
//!
//! | module | Node |
//! |---|---|
//! | [`workstation`] | identity/workstation-fingerprint.mjs, workstation-profile.mjs (family / SKU / kernel) |
//! | [`profile`] | identity/slot-machine-profile.mjs:163-188, 1496-1867 (projection, ensure, restore) |
//! | `machine_spec::regenerate_machine_identity` | vm/machine-spec.mjs:422 |
//! | [`computer`] | identity/slot-computer.mjs (kin-computer driving, directory reads, `rememberComputer`), kvm-fingerprint-uuid.mjs, rfc4122-uuid.mjs |
//! | [`unified`] | identity/unified-identity.mjs (Gemini: sanitize, read, collect, materialize), slot-computer.mjs:573 `syncComputerSystemTimezone` |
//! | [`native`] | identity/unified-identity.mjs (Gemini: `createUnifiedComputerIdentity`, `syncUnifiedIdentityNetwork`, `deriveDeviceIdentifiers`), slot-computer.mjs:166 `computerWritesIdentity` |
//! | [`projection`] | slot-computer.mjs:343-505, 537-690 (`10-slot-preset.json`, timezone/localtime, Docker `runtime-etc/{passwd,group}`) |
//! | [`custom_spec`] | (Rust only) `/specs` hand-filled specs, user computer databases, slot-pinned `kin-computer` input |
//! | [`source`] | the production `IdentitySource` / `CreateEnv` / `PackageIdentity` identity |
//!
//! Every random draw goes through [`crate::machine_spec::MachineRandom`]
//! (`crypto.randomInt` / `randomBytes` / `randomUUID`) in Node's call order,
//! so the golden tests replay the exact values a seeded Node run drew.

pub mod computer;
pub mod custom_spec;
pub mod native;
pub mod profile;
pub mod projection;
pub mod source;
pub mod unified;
pub mod workstation;

/// `fs.mkdirSync(dir, { recursive: true, mode: 0o755 })` (new directories 0755 & ~umask).
pub(crate) fn mkdir_p_755(dir: &str) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(dir)
}

use crate::env::SlotEnv;
use crate::jscompat_local::json::{JsObject, JsValue};
use crate::machine_profile::{ProfileInput, derive_slot_machine_profile, three_os_opt_in};

/// The rotated 3-OS profile of a traits reset (vm/vm-recreate.mjs:243-254):
/// `deriveSlotMachineProfile({ accountUuid: '', email: '', reseedNonce,
/// fallbackSeed: `${prev.id}:${reseedNonce}`, enable3Os, timezoneHint, locale })`.
pub fn rotated_machine_profile(
    prev: &JsObject,
    reseed_nonce: &str,
    timezone: &JsValue,
    locale: Option<&JsValue>,
    pepper: &str,
    env: &SlotEnv,
) -> JsObject {
    let enable = prev.get("machine_profile_mode").and_then(JsValue::as_str) == Some("3os")
        || prev.get("machine_profile_opt_in") == Some(&JsValue::Bool(true));
    let mut flags = JsObject::new();
    if enable {
        flags.set("enable3Os", true);
    }
    let id = match prev.get("id") {
        Some(v) => v.to_js_string(),
        None => "undefined".into(),
    };
    derive_slot_machine_profile(&ProfileInput {
        reseed_nonce: reseed_nonce.to_string(),
        fallback_seed: format!("{id}:{reseed_nonce}"),
        pepper: pepper.to_string(),
        // A slot built as a chosen computer system keeps that system across resets.
        os_family: profile::record_computer_os_family(prev).to_string(),
        three_os: three_os_opt_in(&JsValue::Object(flags), env),
        timezone_hint: profile::string_or_empty(Some(timezone)),
        locale: profile::string_or_empty(locale),
        ..ProfileInput::default()
    })
}
