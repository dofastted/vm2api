use serde_json::Value;

pub(super) fn extract_top_level_json_keys(raw: &str) -> Vec<String> {
    let bytes = raw.as_bytes();
    let mut keys = Vec::new();
    let mut depth = 0i32;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'{' | b'[' => {
                depth += 1;
                i += 1;
            }
            b'}' | b']' => {
                depth -= 1;
                i += 1;
            }
            b'"' => {
                let start = i + 1;
                i += 1;
                while i < bytes.len() {
                    if bytes[i] == b'\\' {
                        i += 2;
                        continue;
                    }
                    if bytes[i] == b'"' {
                        break;
                    }
                    i += 1;
                }
                let end = i;
                i += 1;
                while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
                if depth == 1 && i < bytes.len() && bytes[i] == b':' {
                    keys.push(raw[start..end].to_owned());
                    i += 1;
                }
            }
            _ => i += 1,
        }
    }
    keys
}

pub(super) fn count_cache_control(v: &Value) -> usize {
    match v {
        Value::Object(map) => {
            usize::from(map.get("cache_control").is_some_and(Value::is_object))
                + map.values().map(count_cache_control).sum::<usize>()
        }
        Value::Array(arr) => arr.iter().map(count_cache_control).sum(),
        _ => 0,
    }
}
