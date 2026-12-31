use crate::jscompat_local::string::js_trim;
use crate::jscompat_local::value::{Js, to_js_string_or_empty};
use std::collections::HashMap;
use std::sync::OnceLock;

static TABLE: &str = include_str!("tz_table.tsv");

fn table() -> &'static HashMap<String, &'static str> {
    static MAP: OnceLock<HashMap<String, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| {
        let mut m = HashMap::new();
        for line in TABLE.lines() {
            if let Some((name, resolved)) = line.split_once('\t') {
                m.insert(name.to_ascii_lowercase(), resolved);
            }
        }
        m
    })
}

pub fn valid_timezone_str(value: &str) -> String {
    let tz = js_trim(value);
    if tz.is_empty() || tz.starts_with('+') || tz.starts_with('-') {
        return String::new();
    }
    table()
        .get(&tz.to_ascii_lowercase())
        .map(|s| (*s).to_owned())
        .unwrap_or_default()
}

pub fn valid_timezone(value: Js<'_>) -> String {
    valid_timezone_str(&to_js_string_or_empty(value))
}
