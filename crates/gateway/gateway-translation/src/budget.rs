use vm2_jscompat::regexp::Re;
use vm2_jscompat::string::{JsString, eq_str};

use crate::error::TranslationError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BudgetPolicy {
    pub prompt_window_ms: u64,
    pub reply_reserve_ms: u64,
    pub max_retries: u32,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Budget {
    pub tier: &'static str,
    pub attempt_ms: u64,
    pub until_ms: f64,
    pub retries: u32,
}

/// JS `Math.min` semantics: NaN propagates (unlike `f64::min`).
fn js_min(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.min(b)
    }
}

pub fn prompt_budget(
    length: usize,
    start_ms: f64,
    policy: &BudgetPolicy,
    deadline_ms: Option<f64>,
) -> Budget {
    let (tier, attempt, total): (&'static str, u64, u64) = if length <= 2000 {
        ("short", 15_000, 32_000)
    } else if length <= 8000 {
        ("medium", 30_000, 65_000)
    } else {
        ("long", 60_000, 90_000)
    };
    let outer = policy.prompt_window_ms;
    let end = js_min(
        deadline_ms.unwrap_or(f64::INFINITY),
        if outer != 0 {
            start_ms + outer as f64
        } else {
            f64::INFINITY
        },
    );
    let cap = if end.is_finite() {
        end - policy.reply_reserve_ms as f64
    } else {
        start_ms + 25_000.0
    };
    Budget {
        tier,
        attempt_ms: attempt,
        until_ms: js_min(start_ms + total as f64, cap),
        retries: 1.min(policy.max_retries),
    }
}

pub fn remaining_ms(budget: &Budget, now_ms: f64) -> Result<u64, TranslationError> {
    let ms = (budget.until_ms - now_ms).floor();
    if ms < 1.0 {
        return Err(TranslationError::new("translation_timeout"));
    }
    Ok(js_min(ms, budget.attempt_ms as f64) as u64)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Piece {
    pub text: JsString,
    pub space: JsString,
}

static PIECE_TOKEN: Re = Re::new("⟦[^⟧]*⟧|.", "gsu");
static ASCII: Re = Re::new(r"[\x00-\x7f]", "");
static LEADING_SPACE: Re = Re::new(r"^\s*", "");
static SENTENCE_END: Re = Re::new("[。！？!?]$", "u");
static SPACE: Re = Re::new(r"\s", "");

pub fn plan_pieces(text: &[u16]) -> Result<Vec<Piece>, TranslationError> {
    let too_large = || TranslationError::new("translation_input_too_large");
    // Signed diff: trailing whitespace after `cut` can advance `from` past `end`.
    let over_length = |end: usize, from: usize| (end as i64 - from as i64) > 64_000;
    let mut pieces: Vec<Piece> = Vec::new();
    let mut from = 0;
    let mut cost = 0.0;
    let mut cut = 0;
    let mut at_cut = 0.0;
    for m in PIECE_TOKEN.iter(text) {
        let token = m.text(text);
        cost += if token.len() > 2 {
            token.len() as f64
        } else if ASCII.test(token) {
            0.5
        } else {
            1.5
        };
        let end = m.end();
        if cost > 6144.0 || over_length(end, from) {
            if cut <= from || pieces.len() >= 3 {
                return Err(too_large());
            }
            let rest = &text[cut..];
            let space = LEADING_SPACE
                .find(rest)
                .map(|m| m.text(rest).to_vec())
                .unwrap_or_default();
            let space_len = space.len();
            pieces.push(Piece {
                text: text[from..cut].to_vec(),
                space,
            });
            from = cut + space_len;
            cost -= at_cut;
            if cost > 6144.0 || over_length(end, from) {
                return Err(too_large());
            }
        }
        if SENTENCE_END.test(token)
            || (eq_str(token, ".") && text.get(end..end + 1).is_some_and(|t| SPACE.test(t)))
        {
            cut = end;
            at_cut = cost;
        }
    }
    if from < text.len() {
        pieces.push(Piece {
            text: text[from..].to_vec(),
            space: Vec::new(),
        });
    }
    Ok(pieces)
}

#[cfg(test)]
mod tests {
    use super::*;
    use vm2_jscompat::string::w;

    const POLICY: BudgetPolicy = BudgetPolicy {
        max_retries: 2,
        prompt_window_ms: 120_000,
        reply_reserve_ms: 15_000,
    };

    #[test]
    fn tiers_attempt_and_until_follow_the_js_table() {
        let plan = |n: usize| prompt_budget(n, 0.0, &POLICY, None);
        assert_eq!(
            [2000, 2001, 8000, 8001].map(|n| {
                let budget = plan(n);
                (budget.tier, budget.attempt_ms, budget.until_ms)
            }),
            [
                ("short", 15_000, 32_000.0),
                ("medium", 30_000, 65_000.0),
                ("medium", 30_000, 65_000.0),
                ("long", 60_000, 90_000.0),
            ],
        );
        assert_eq!(plan(8001).retries, 1);
    }

    #[test]
    fn earlier_caller_deadline_and_old_config_without_window() {
        assert_eq!(
            prompt_budget(8001, 0.0, &POLICY, Some(45_000.0)).until_ms,
            30_000.0
        );
        let old = BudgetPolicy {
            prompt_window_ms: 0,
            ..POLICY
        };
        assert_eq!(prompt_budget(8001, 0.0, &old, None).until_ms, 25_000.0);
    }

    #[test]
    fn the_deadline_only_shrinks_and_everything_is_on_the_callers_clock() {
        assert_eq!(
            prompt_budget(8001, 0.0, &POLICY, Some(200_000.0)).until_ms,
            90_000.0
        );
        assert_eq!(prompt_budget(1, 1_000.0, &POLICY, None).until_ms, 33_000.0);
        assert_eq!(
            prompt_budget(1, 0.0, &POLICY, Some(20_000.0)).until_ms,
            5_000.0
        );
        let old = BudgetPolicy {
            prompt_window_ms: 0,
            ..POLICY
        };
        assert_eq!(prompt_budget(1, 100.0, &old, None).until_ms, 25_100.0);
        let wide = BudgetPolicy {
            prompt_window_ms: 1_000_000,
            ..POLICY
        };
        assert_eq!(prompt_budget(1, 0.0, &wide, None).until_ms, 32_000.0);
    }

    #[test]
    fn retries_are_shared_and_capped_at_one() {
        assert_eq!(
            prompt_budget(
                1,
                0.0,
                &BudgetPolicy {
                    max_retries: 0,
                    ..POLICY
                },
                None
            )
            .retries,
            0
        );
        assert_eq!(
            prompt_budget(
                1,
                0.0,
                &BudgetPolicy {
                    max_retries: 9,
                    ..POLICY
                },
                None
            )
            .retries,
            1
        );
    }

    #[test]
    fn remaining_is_floored_capped_and_times_out() {
        let budget = prompt_budget(8001, 0.0, &POLICY, None);
        assert_eq!(remaining_ms(&budget, 0.0), Ok(60_000));
        assert_eq!(remaining_ms(&budget, 30_000.0), Ok(60_000));
        assert_eq!(remaining_ms(&budget, 30_000.5), Ok(59_999));
        assert_eq!(remaining_ms(&budget, 89_999.0), Ok(1));
        let timeout = Err(TranslationError::new("translation_timeout"));
        assert_eq!(remaining_ms(&budget, 89_999.9), timeout);
        assert_eq!(remaining_ms(&budget, 90_000.0), timeout);
        assert_eq!(remaining_ms(&budget, 90_001.0), timeout);
        let short = prompt_budget(10, 0.0, &POLICY, None);
        assert_eq!(short.until_ms, 32_000.0);
        assert_eq!(remaining_ms(&short, 0.0), Ok(15_000));
    }

    #[test]
    fn unsplittable_text_never_plans() {
        for n in [64_001, 256_001] {
            let text = w(&"查".repeat(n));
            assert_eq!(
                plan_pieces(&text),
                Err(TranslationError::new("translation_input_too_large")),
                "{n}"
            );
        }
        let text = w(&format!("。{}", "查".repeat(4097)));
        assert_eq!(
            plan_pieces(&text),
            Err(TranslationError::new("translation_input_too_large"))
        );
        let text = w(&format!("。{}⟦ab⟧", "查".repeat(4095)));
        assert_eq!(
            plan_pieces(&text),
            Err(TranslationError::new("translation_input_too_large"))
        );
    }

    #[test]
    fn splittable_text_cuts_after_sentence_punctuation() {
        let input = format!("{} 不要删除 37。", "检查。".repeat(1600));
        assert_eq!(
            plan_pieces(&w(&input)),
            Ok(vec![
                Piece {
                    text: w(&"检查。".repeat(1365)),
                    space: Vec::new(),
                },
                Piece {
                    text: w(&format!("{} 不要删除 37。", "检查。".repeat(235))),
                    space: Vec::new(),
                },
            ])
        );
        let input = "x。 ".repeat(2459);
        assert_eq!(
            plan_pieces(&w(&input)),
            Ok(vec![
                Piece {
                    text: w(&format!("{}x。", "x。 ".repeat(2456))),
                    space: w(" "),
                },
                Piece {
                    text: w(&"x。 ".repeat(2)),
                    space: Vec::new(),
                },
            ])
        );
        let input = format!("ab. {}", "查".repeat(4095));
        assert_eq!(
            plan_pieces(&w(&input)),
            Ok(vec![
                Piece {
                    text: w("ab."),
                    space: w(" "),
                },
                Piece {
                    text: w(&"查".repeat(4095)),
                    space: Vec::new(),
                },
            ])
        );
    }

    #[test]
    fn boundary_cases_around_the_cut() {
        assert_eq!(plan_pieces(&[]), Ok(Vec::new()));
        assert_eq!(
            plan_pieces(&w("导出3行。Export 3 rows.")),
            Ok(vec![Piece {
                text: w("导出3行。Export 3 rows."),
                space: Vec::new(),
            }])
        );
        let input = format!("。{}⟦a⟧", "查".repeat(4094));
        assert_eq!(
            plan_pieces(&w(&input)),
            Ok(vec![
                Piece {
                    text: w("。"),
                    space: Vec::new(),
                },
                Piece {
                    text: w(&format!("{}⟦a⟧", "查".repeat(4094))),
                    space: Vec::new(),
                },
            ])
        );
        let input = format!("{} ", "x。".repeat(3072));
        assert_eq!(
            plan_pieces(&w(&input)),
            Ok(vec![Piece {
                text: w(&"x。".repeat(3072)),
                space: w(" "),
            }])
        );
    }
}
