use crate::jscompat_local::string::js_trim;

pub fn client_ip(
    x_real_ip: Option<&str>,
    x_forwarded_for: Option<&str>,
    peer: Option<&str>,
) -> String {
    let real = js_trim(x_real_ip.unwrap_or(""));
    if !real.is_empty() {
        return normalize_ip(real);
    }
    let fwd = x_forwarded_for
        .unwrap_or("")
        .split(',')
        .next()
        .unwrap_or("");
    let fwd = js_trim(fwd);
    if !fwd.is_empty() {
        return normalize_ip(fwd);
    }
    normalize_ip(peer.unwrap_or(""))
}

pub fn came_through_proxy(x_real_ip: Option<&str>, x_forwarded_for: Option<&str>) -> bool {
    !js_trim(x_real_ip.unwrap_or("")).is_empty()
        || !js_trim(x_forwarded_for.unwrap_or("")).is_empty()
}

fn normalize_ip(value: &str) -> String {
    let ip = js_trim(value);
    ip.strip_prefix("::ffff:").unwrap_or(ip).to_owned()
}
