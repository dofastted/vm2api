use super::{CandidateMatch, LazyLock, RedactorConfig, Regex};

struct Detector {
    kind: &'static str,
    default: bool,
    pattern: Regex,
}

// Capture only the value. Keep labels, paths and shell syntax intact when the
// response is reconstructed from the per-attempt placeholder map.
static DETECTORS: LazyLock<Vec<Detector>> = LazyLock::new(|| {
    [
        ("ssn",true,r"\b([0-9]{3}-[0-9]{2}-[0-9]{4})\b"),
        ("passport",true,r"(?i)(?:passport(?:\s*(?:number|no\.?))?|护照(?:号)?|パスポート)[\s:#：=]*([A-Z0-9]{6,12})\b"),
        ("iban",true,r"\b([A-Z]{2}[0-9]{2}(?: ?[A-Z0-9]{4}){2,7}(?: ?[A-Z0-9]{1,3})?)\b"),
        ("birthday",true,r"(?i)(?:birthday|dob|born(?: on)?|生日)[\s:：=]*([0-9]{1,4}[-/.年][0-9]{1,2}[-/.月][0-9]{1,4}日?)"),
        ("mac",true,r"(?i)\b((?:[0-9a-f]{2}:){5}[0-9a-f]{2}|(?:[0-9a-f]{2}-){5}[0-9a-f]{2})\b"),
        ("serial",true,r"(?i)(?:\bS/N|\bSerial(?: Number)?|序列号)[\s:：=#]+([A-Z0-9][A-Z0-9_-]{3,})\b"),
        ("home",false,r"(?i)(?:/Users/|/home/|[a-z]:\\Users\\)([^/\\\s]+)"),
        ("userhost",false,r"(?im)(?:^|\bssh\s+|\b(?:hostname|user)[\s:=]+)([a-z0-9_.-]+@[a-z0-9_.-]+)"),
        ("ip",false,r"\b([0-9]{1,3}(?:\.[0-9]{1,3}){3})\b"),
        ("bucket",false,r"(?i)\b(?:s3|gs|oss|cos)://([a-z0-9._-]+)"),
    ].into_iter().map(|(kind,default,pattern)|Detector{kind,default,pattern:Regex::new(pattern).expect("static personal detector")}).collect()
});

fn valid_iban(value: &str) -> bool {
    let compact = value.replace(' ', "");
    if !(15..=34).contains(&compact.len()) {
        return false;
    }
    let mut remainder = 0u32;
    for byte in compact[4..].bytes().chain(compact[..4].bytes()) {
        remainder = if byte.is_ascii_digit() {
            remainder * 10 + u32::from(byte - b'0')
        } else {
            remainder * 100 + u32::from(byte - b'A') + 10
        } % 97;
    }
    remainder == 1
}

fn public_ip(value: &str) -> bool {
    let Ok(ip) = value.parse::<std::net::Ipv4Addr>() else {
        return false;
    };
    !ip.is_private()
        && !ip.is_loopback()
        && !ip.is_link_local()
        && !ip.is_documentation()
        && !ip.is_multicast()
        && !matches!(
            ip.octets(),
            [0 | 240..=255, ..] | [100, 64..=127, ..] | [198, 18..=19, ..] | [192, 0, 0, _]
        )
}

pub(super) fn collect_panel_personal_matches(
    slice: &str,
    config: &RedactorConfig,
    out: &mut Vec<CandidateMatch>,
) {
    for detector in DETECTORS.iter() {
        if !config
            .kinds
            .get(detector.kind)
            .copied()
            .unwrap_or(detector.default)
        {
            continue;
        }
        for captures in detector.pattern.captures_iter(slice) {
            let Some(value) = captures.get(1) else {
                continue;
            };
            let text = value.as_str();
            let valid = match detector.kind {
                "ssn" => {
                    !matches!(&text[..3], "000" | "666")
                        && !text.starts_with('9')
                        && &text[4..6] != "00"
                        && &text[7..] != "0000"
                }
                "ip" => public_ip(text),
                "iban" => valid_iban(text),
                _ => true,
            };
            if valid {
                out.push(CandidateMatch {
                    start: value.start(),
                    end: value.end(),
                    label: detector.kind.to_ascii_uppercase(),
                });
            }
        }
    }
}
