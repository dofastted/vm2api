pub mod computer;
pub mod custom_spec;
pub mod native;
pub mod profile;
pub mod projection;
pub mod source;
pub mod unified;
pub mod workstation;

pub(crate) fn mkdir_p_755(dir: &str) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o755)
        .create(dir)
}

use crate::env::SlotEnv;
use crate::jscompat_local::json::{JsObject, JsValue};
use crate::machine_profile::{ProfileInput, derive_slot_machine_profile};

pub fn rotated_machine_profile(
    prev: &JsObject,
    reseed_nonce: &str,
    timezone: &JsValue,
    locale: Option<&JsValue>,
    pepper: &str,
    _env: &SlotEnv,
) -> JsObject {
    let id = match prev.get("id") {
        Some(v) => v.to_js_string(),
        None => "undefined".into(),
    };
    derive_slot_machine_profile(&ProfileInput {
        reseed_nonce: reseed_nonce.to_string(),
        fallback_seed: format!("{id}:{reseed_nonce}"),
        pepper: pepper.to_string(),
        os_family: "linux".to_string(),
        three_os: false,
        timezone_hint: profile::string_or_empty(Some(timezone)),
        locale: profile::string_or_empty(locale),
        ..ProfileInput::default()
    })
}
