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
    let os_family = {
        let rec = profile::record_computer_os_family(prev);
        if !rec.is_empty() {
            rec.to_string()
        } else {
            let ex = prev
                .get("machine_profile")
                .and_then(|p| p.get("os_family"))
                .and_then(JsValue::as_str)
                .map(crate::machine_profile::normalize_os_family)
                .unwrap_or("");
            if !ex.is_empty() {
                ex.to_string()
            } else {
                "linux".to_string()
            }
        }
    };
    let arch = prev
        .get("computer_arch")
        .or_else(|| prev.get("machine_profile").and_then(|p| p.get("arch")))
        .and_then(JsValue::as_str)
        .unwrap_or("")
        .to_string();
    derive_slot_machine_profile(&ProfileInput {
        reseed_nonce: reseed_nonce.to_string(),
        fallback_seed: format!("{id}:{reseed_nonce}"),
        pepper: pepper.to_string(),
        os_family,
        arch,
        three_os: true,
        timezone_hint: profile::string_or_empty(Some(timezone)),
        locale: profile::string_or_empty(locale),
        ..ProfileInput::default()
    })
}
