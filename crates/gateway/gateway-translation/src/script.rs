//! IT vocabulary adapted from `xidongyuandong/claude-code-fanyi` (MIT; see `terms/LICENSE-claude-code-fanyi`).

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

const IT_PHRASES: &str = include_str!("../terms/ITPhrases.txt");

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Script {
    Hant,
    Hans,
}

struct Terms {
    map: HashMap<String, String>,
    first: HashSet<char>,
    longest: usize,
}

impl Terms {
    fn load(script: Script) -> Self {
        let mut map = HashMap::new();
        let mut first = HashSet::new();
        let mut longest = 1;
        for line in IT_PHRASES.split('\n') {
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut columns = line.split('\t');
            let hans = columns.next().unwrap_or("");
            let hant = columns.next().unwrap_or("");
            let only = columns.next().unwrap_or("");
            if hans.is_empty() || hant.is_empty() {
                continue;
            }
            let (key, value) = match script {
                Script::Hant if only != "t2s" => (hans, hant),
                Script::Hans if only != "s2t" => (hant, hans),
                _ => continue,
            };
            if map.contains_key(key) {
                continue;
            }
            first.insert(key.chars().next().unwrap_or('\u{0}'));
            longest = longest.max(key.chars().count());
            map.insert(key.to_owned(), value.to_owned());
        }
        Self {
            map,
            first,
            longest,
        }
    }
}

static TERMS_HANT: OnceLock<Terms> = OnceLock::new();
static TERMS_HANS: OnceLock<Terms> = OnceLock::new();

fn terms(script: Script) -> &'static Terms {
    match script {
        Script::Hant => TERMS_HANT.get_or_init(|| Terms::load(Script::Hant)),
        Script::Hans => TERMS_HANS.get_or_init(|| Terms::load(Script::Hans)),
    }
}

pub fn convert_script(text: &str, script: Script) -> String {
    let terms = terms(script);
    let target = match script {
        Script::Hant => zhconv::Variant::ZhTW,
        Script::Hans => zhconv::Variant::ZhCN,
    };
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    // Lock vocabulary hits so `zhconv` converts only the gaps between them (prevents double conversion).
    let mut gap_start = 0usize;
    let mut i = 0usize;
    while i < chars.len() {
        if terms.first.contains(&chars[i]) {
            let mut n = terms.longest.min(chars.len() - i);
            while n > 0 {
                let key: String = chars[i..i + n].iter().collect();
                if let Some(value) = terms.map.get(&key) {
                    if gap_start < i {
                        out.push_str(&zhconv::zhconv(
                            &chars[gap_start..i].iter().collect::<String>(),
                            target,
                        ));
                    }
                    out.push_str(value);
                    i += n;
                    gap_start = i;
                    break;
                }
                n -= 1;
            }
            if n == 0 {
                i += 1;
            }
        } else {
            i += 1;
        }
    }
    if gap_start < chars.len() {
        out.push_str(&zhconv::zhconv(
            &chars[gap_start..].iter().collect::<String>(),
            target,
        ));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const HANS: &str = "软件信息内存运行时抽象类实例";

    #[test]
    fn to_traditional_matches_the_pinned_it_vocabulary() {
        assert_eq!(
            convert_script(HANS, Script::Hant),
            "軟體資訊記憶體執行階段抽象類別實例"
        );
        assert_eq!(convert_script("运行时错误", Script::Hant), "執行階段錯誤");
        assert_eq!(
            convert_script("继续优化登录接口，不要修改数据库。", Script::Hant),
            "繼續最佳化登入介面，不要修改資料庫。"
        );
    }

    #[test]
    fn to_simplified_matches_the_pinned_it_vocabulary() {
        assert_eq!(convert_script("工作階段與協定", Script::Hans), "会话与协议");
        assert_eq!(
            convert_script("軟體與「資訊」", Script::Hans),
            "软件与「信息」"
        );
        assert_eq!(
            convert_script("檢查軟體的執行階段錯誤與記憶體用量。", Script::Hans),
            "检查软件的运行时错误与内存用量。"
        );
    }

    #[test]
    fn the_vocabulary_wins_and_is_locked_against_the_dictionary() {
        assert_eq!(convert_script("返回值", Script::Hant), "回傳值");
        assert_eq!(convert_script("回傳值", Script::Hans), "返回值");
        assert_eq!(convert_script("会话", Script::Hant), "會話");
        assert_eq!(convert_script("工作階段", Script::Hans), "会话");
    }

    #[test]
    fn text_without_vocabulary_hits_follows_the_dictionary_and_untouched_text_round_trips() {
        let plain = "检查软件的运行时错误和内存使用情况。English, digits 123 and 🚏 stay.";
        let hant = convert_script(plain, Script::Hant);
        assert!(hant.contains("軟體") && hant.contains("執行階段"), "{hant}");
        assert!(hant.ends_with("English, digits 123 and 🚏 stay."), "{hant}");
        assert_eq!(convert_script(&hant, Script::Hans), plain);
        assert_eq!(convert_script("", Script::Hant), "");
        assert_eq!(convert_script("𝟘会话", Script::Hant), "𝟘會話");
    }

    #[test]
    fn the_vocabulary_file_keeps_its_shape() {
        let hant = terms(Script::Hant);
        assert!(hant.longest >= 4, "longest key: {}", hant.longest);
        assert_eq!(hant.map.get("参数").map(String::as_str), Some("參數"));
        let hans = terms(Script::Hans);
        assert_eq!(hans.map.get("引數").map(String::as_str), Some("参数"));
        assert_eq!(hans.map.get("參數").map(String::as_str), Some("参数"));
    }
}
