use super::*;

pub(super) fn is_gpt(id: &str) -> bool {
    let s = trim(id).to_lowercase();
    s.starts_with("gpt")
        && ![
            "whisper",
            "tts-",
            "dall-e",
            "chatgpt-image",
            "gpt-image",
            "text-embedding",
            "text-moderation",
            "omni-moderation",
            "davinci",
            "babbage",
            "curie",
        ]
        .iter()
        .any(|p| s.starts_with(p))
}

pub fn validate_official_model(
    policy: &ModelPolicy,
    model: &str,
    ids: &[String],
) -> Result<String, Value> {
    let m = trim(model).to_owned();
    if m.is_empty() {
        return Err(
            json!({ "message": "model is required. Use a model from the gateway model catalog.", "type": "invalid_request_error", "code": "model_required" }),
        );
    }
    let popped = m
        .split('/')
        .rfind(|p| !p.is_empty())
        .unwrap_or(&m)
        .to_owned();
    let bare = canonicalize_dotted(
        vm2_sched_helpers::dataplane::model_policy::strip_claude_code_1m_suffix(&popped),
    );
    let lower = bare.to_lowercase();
    let foreign = ["gemini", "deepseek", "mistral", "grok", "text-", "davinci"]
        .iter()
        .any(|p| lower.starts_with(p))
        || (["gpt-", "o1", "o3", "o4"]
            .iter()
            .any(|p| lower.starts_with(p))
            && !is_gpt(&bare));
    if foreign {
        return Err(
            json!({ "message": format!("model '{m}' is not supported. Only official Claude and Codex models are accepted."), "type": "invalid_request_error", "code": "model_not_supported", "param": "model" }),
        );
    }
    let resolved = resolve_catalog_model(policy, &m, ids);
    match resolved {
        Some(id) => {
            if policy.entry(&id).get("enabled") == Some(&Value::Bool(false)) {
                return Err(
                    json!({ "message": format!("model '{m}' is disabled by gateway model policy."), "type": "invalid_request_error", "code": "model_disabled", "param": "model" }),
                );
            }
            Ok(id)
        }
        None => Err(
            json!({ "message": format!("model '{m}' is not recognized by the gateway model catalog. Request rejected; no hop."), "type": "invalid_request_error", "code": "model_not_supported", "param": "model" }),
        ),
    }
}

fn canonicalize_dotted(s: &str) -> String {
    if !s.to_lowercase().starts_with("claude-") {
        return s.to_owned();
    }
    let c: Vec<char> = s.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < c.len() {
        if c[i].is_ascii_digit()
            && c.get(i + 1) == Some(&'.')
            && c.get(i + 2).is_some_and(char::is_ascii_digit)
        {
            out.push(c[i]);
            out.push('-');
            i += 2;
            continue;
        }
        out.push(c[i]);
        i += 1;
    }
    out
}

fn model_rank(id: &str) -> Vec<i64> {
    let lower = id.to_lowercase();
    let mut body = id;
    for f in ["opus", "sonnet", "haiku", "fable", "mythos", "3"] {
        let p = format!("claude-{f}-");
        if lower.starts_with(&p) {
            body = &id[p.len()..];
            break;
        }
    }
    body.split(['-', '.'])
        .map(|p| {
            if !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) {
                p.parse().unwrap_or(-1)
            } else {
                -1
            }
        })
        .collect()
}

fn cmp_rank(a: &str, b: &str) -> std::cmp::Ordering {
    let (ra, rb) = (model_rank(a), model_rank(b));
    for i in 0..ra.len().max(rb.len()) {
        let (da, db) = (*ra.get(i).unwrap_or(&-1), *rb.get(i).unwrap_or(&-1));
        if da != db {
            return db.cmp(&da);
        }
    }
    std::cmp::Ordering::Equal
}

fn undated(id: &str) -> &str {
    let b = id.as_bytes();
    if b.len() > 9 && b[b.len() - 9] == b'-' && b[b.len() - 8..].iter().all(u8::is_ascii_digit) {
        &id[..id.len() - 9]
    } else {
        id
    }
}

fn latest_undated(raw: &str, ids: &[String]) -> Option<String> {
    let lower = raw.to_lowercase();
    if lower.is_empty() {
        return None;
    }
    let mut hits: Vec<&String> = ids
        .iter()
        .filter(|id| undated(id).to_lowercase() == lower)
        .collect();
    hits.sort_by(|a, b| cmp_rank(a, b));
    hits.first().map(|s| (*s).clone())
}

fn policy_alias_to_catalog(policy: &ModelPolicy, raw: &str, ids: &[String]) -> Option<String> {
    let lower = raw.to_lowercase();
    let mut cands: Vec<String> = Vec::new();
    if let Some(t) = policy
        .doc()
        .pointer(&format!(
            "/aliases/{}",
            lower.replace('~', "~0").replace('/', "~1")
        ))
        .filter(|v| truthy(Some(v)))
    {
        cands.push(string(Some(t)));
    }
    if let Some(ms) = policy.doc().get("models").and_then(Value::as_object) {
        for (id, cfg) in ms {
            if id.to_lowercase() == lower {
                cands.push(id.clone());
            }
            if cfg
                .get("aliases")
                .and_then(Value::as_array)
                .is_some_and(|a| a.iter().any(|x| string(Some(x)).to_lowercase() == lower))
            {
                cands.push(id.clone());
            }
        }
    }
    for c in cands {
        if let Some(x) = ids.iter().find(|x| x.to_lowercase() == c.to_lowercase()) {
            return Some(x.clone());
        }
        if let Some(d) = latest_undated(&c, ids) {
            return Some(d);
        }
    }
    None
}

fn resolve_catalog_model(policy: &ModelPolicy, raw: &str, ids: &[String]) -> Option<String> {
    let m = trim(raw);
    let popped = m.split('/').rfind(|p| !p.is_empty()).unwrap_or(m);
    let bare = canonicalize_dotted(
        vm2_sched_helpers::dataplane::model_policy::strip_claude_code_1m_suffix(popped),
    );
    let lower = bare.to_lowercase();
    if lower == "auto" {
        return Some("auto".into());
    }
    if ["sonnet", "opus", "haiku", "fable"].contains(&lower.as_str()) {
        if lower == "opus" {
            if let Some(p) = policy_alias_to_catalog(policy, &lower, ids) {
                return Some(p);
            }
        }
        let mut pref: Vec<&String> = ids
            .iter()
            .filter(|id| {
                let l = id.to_lowercase();
                l.starts_with(&format!("claude-{lower}-"))
                    && !l.ends_with("-fast")
                    && !l.ends_with("-latest")
                    && !has_v_suffix(&l)
            })
            .collect();
        pref.sort_by(|a, b| cmp_rank(a, b));
        if let Some(x) = pref.first() {
            return Some((*x).clone());
        }
    }
    let id = if lower.starts_with("claude-") {
        bare.clone()
    } else {
        vm2_sched_helpers::dataplane::model_policy::strip_claude_code_1m_suffix(m).to_owned()
    };
    if ids.iter().any(|x| x.to_lowercase() == id.to_lowercase()) {
        return Some(id);
    }
    if let Some(d) = latest_undated(&id, ids) {
        return Some(d);
    }
    policy_alias_to_catalog(policy, &id, ids)
}

fn has_v_suffix(l: &str) -> bool {
    l.rfind("-v").is_some_and(|i| {
        let t = &l[i + 2..];
        !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit())
    })
}

pub fn default_test_model(policy: &ModelPolicy) -> Option<String> {
    let mut ids: Vec<String> =
        vm2_sched_helpers::dataplane::catalog::list_official_models(policy, &[], "model-policy")
            .iter()
            .filter_map(|m| m.get("id").and_then(Value::as_str).map(str::to_owned))
            .collect();
    if ids.is_empty() {
        ids = policy
            .doc()
            .get("models")
            .and_then(Value::as_object)
            .map(|ms| {
                ms.iter()
                    .filter(|(_, c)| c.get("enabled") != Some(&Value::Bool(false)))
                    .map(|(k, _)| k.clone())
                    .collect()
            })
            .unwrap_or_default();
    }
    let rank = |id: &str| {
        let s = id.to_lowercase();
        if s.contains("haiku") {
            0
        } else if s.contains("sonnet") {
            1
        } else if s.contains("opus") {
            2
        } else {
            3
        }
    };
    let mut ids: Vec<String> = ids.into_iter().filter(|id| !is_gpt(id)).collect();
    ids.sort_by(|a, b| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| crate::js::locale_cmp(a, b))
    });
    ids.into_iter().next()
}

fn gpt_rank(id: &str) -> i64 {
    let s = id.to_ascii_lowercase();
    let mini = if s.contains("mini") || s.contains("nano") {
        1_i64
    } else {
        0_i64
    };
    let parse_ver = |prefix: &str| -> Option<(i64, i64)> {
        let pos = s.find(prefix)?;
        let rest = &s[pos + prefix.len()..];
        let mut digits = rest.split(|c: char| !c.is_ascii_digit());
        let maj_str = digits.next().filter(|p| !p.is_empty())?;
        let major: i64 = maj_str.parse().ok()?;
        let after_maj = &rest[maj_str.len()..];
        let minor = if let Some(dot_rest) = after_maj.strip_prefix('.') {
            let min_str: String = dot_rest.chars().take_while(char::is_ascii_digit).collect();
            min_str.parse::<i64>().unwrap_or(0)
        } else {
            0
        };
        Some((major, minor))
    };
    let (major, minor) = parse_ver("gpt-")
        .or_else(|| parse_ver("codex-"))
        .unwrap_or((0, 0));
    mini * 1000 - major * 10 - minor
}

pub fn default_gpt_test_model(gpt_policy: &Value) -> Option<String> {
    let models = gpt_policy.get("models").and_then(Value::as_object)?;
    let mut ids: Vec<String> = models
        .iter()
        .filter(|(id, row)| is_gpt(id) && row.get("enabled") != Some(&Value::Bool(false)))
        .map(|(id, _)| id.clone())
        .collect();
    ids.sort_by(|a, b| {
        gpt_rank(a)
            .cmp(&gpt_rank(b))
            .then_with(|| crate::js::locale_cmp(a, b))
    });
    ids.into_iter().next()
}
