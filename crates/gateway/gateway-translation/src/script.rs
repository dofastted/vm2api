//! Simplified <-> Traditional (Taiwan) conversion for the `claude-translation` plugin.
//!
//! Ported from upstream PR #4058 `fanyi/chinese.mjs` (itself from
//! `xidongyuandong/claude-code-fanyi` at `ea00c57e`, MIT — see `terms/LICENSE-claude-code-fanyi`,
//! which also pins what `terms/ITPhrases.txt` was taken from).
//!
//! The original runs OpenCC's dictionary chain (STCharacters/STPhrases -> TWPhrases -> TWVariants,
//! and the reverse) longest-match at a time, with the IT vocabulary (`terms/ITPhrases.txt`)
//! substituted first and *locked*, so a later step cannot convert it again (OpenCC's Taiwan step
//! turns 文件 into 檔案 — right for a file, wrong for a document).
//!
//! Here the OpenCC chain is the `zhconv` crate (Apache-2.0 dictionaries compiled in; `zh-TW` is
//! OpenCC `s2twp`, `zh-CN` is `tw2sp`) and the vocabulary keeps the same lock: a vocabulary hit is
//! replaced and held out, `zhconv` converts only the gaps between hits. Local only — no key, no
//! network, no dictionary files at runtime.

use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

/// Software terms written differently in mainland China and Taiwan:
/// `simplified<TAB>taiwan[<TAB>s2t|t2s]`. Without the third column a pair converts both ways;
/// `s2t` / `t2s` limits it to one direction. Where a key repeats, the first line wins.
const IT_PHRASES: &str = include_str!("../terms/ITPhrases.txt");

/// Target script of a conversion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Script {
    /// Traditional (Taiwan): OpenCC `s2twp`.
    Hant,
    /// Simplified: OpenCC `tw2sp`.
    Hans,
}

/// The IT vocabulary toward one script.
struct Terms {
    /// `from -> to`, keyed by the source word.
    map: HashMap<String, String>,
    /// First characters of every key: positions starting elsewhere need no probe at all.
    first: HashSet<char>,
    /// Longest key, in characters.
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
            // `only !== 't2s'` toward Hant, `only !== 's2t'` toward Hans.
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

/// `convertChinese(text, script)`: the text converted to `Hans` or `Hant`.
pub fn convert_script(text: &str, script: Script) -> String {
    let terms = terms(script);
    let target = match script {
        Script::Hant => zhconv::Variant::ZhTW,
        Script::Hans => zhconv::Variant::ZhCN,
    };
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    // Characters `[gap_start..i)` are still an unlocked run; a hit flushes it through `zhconv`
    // and appends the converted term untouched (the lock).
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
        // #4058 `script conversion uses the pinned IT vocabulary in both directions`.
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
        // #4058 `script conversion uses the pinned IT vocabulary in both directions`.
        assert_eq!(convert_script("工作階段與協定", Script::Hans), "会话与协议");
        assert_eq!(
            convert_script("軟體與「資訊」", Script::Hans),
            "软件与「信息」"
        );
        // The Traditional sample from the plugin's own mode descriptions (#4058 translation-pane).
        assert_eq!(
            convert_script("檢查軟體的執行階段錯誤與記憶體用量。", Script::Hans),
            "检查软件的运行时错误与内存用量。"
        );
    }

    #[test]
    fn the_vocabulary_wins_and_is_locked_against_the_dictionary() {
        // OpenCC's Taiwan wording turns 返回 into 傳回; the vocabulary says 回傳 and the hit must
        // not be converted a second time.
        assert_eq!(convert_script("返回值", Script::Hant), "回傳值");
        assert_eq!(convert_script("回傳值", Script::Hans), "返回值");
        // A `t2s`-only pair never converts toward Traditional (it has no Taiwan-side key there).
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
        // A lone surrogate pair is one character: no hit can start inside it.
        assert_eq!(convert_script("𝟘会话", Script::Hant), "𝟘會話");
    }

    #[test]
    fn the_vocabulary_file_keeps_its_shape() {
        let hant = terms(Script::Hant);
        assert!(hant.longest >= 4, "longest key: {}", hant.longest);
        // The first line wins on a repeated key: 参数 → 參數, not the `t2s`-only 引數.
        assert_eq!(hant.map.get("参数").map(String::as_str), Some("參數"));
        let hans = terms(Script::Hans);
        assert_eq!(hans.map.get("引數").map(String::as_str), Some("参数"));
        assert_eq!(hans.map.get("參數").map(String::as_str), Some("参数"));
    }
}
