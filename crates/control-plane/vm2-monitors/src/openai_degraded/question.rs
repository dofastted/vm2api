use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::ProbeOutcome;

// Prompt from https://github.com/haowang02/cpa-plugin-codex-candy-eval/blob/68e554740e11c373a9127ab5490f23f20bc28e0a/internal/plugin/candy.go
// MIT License
// Copyright (c) 2026 Hao Wang
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
const CANDY_PROMPT: &str = "不使用任何外部工具回答以下问题：

在一个黑色的袋子里放有三种口味的糖果，每种糖果有两种不同的形状（圆形和五角星形，不同的形状靠手感可以分辨）。现已知不同口味的糖和不同形状的数量统计如下表。参赛者需要在活动前决定摸出的糖果数目，那么，最少取出多少个糖果才能保证手中同时拥有不同形状的苹果味和桃子味的糖？（同时手中有圆形苹果味匹配五角星桃子味糖果，或者有圆形桃子味匹配五角星苹果味糖果都满足要求）

        苹果味  桃子味  西瓜味
圆形       7      9      8
五角星形   7      6      4

只回复最终答案的阿拉伯数字，不要解释。";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CustomQuestion {
    pub name: String,
    pub prompt: String,
    pub answer: String,
}

impl CustomQuestion {
    pub(super) fn parse(value: &Value) -> Result<Option<Self>, String> {
        if value.is_null() {
            return Ok(None);
        }
        let mut q: Self = serde_json::from_value(value.clone())
            .map_err(|_| "自定义题需要题名、题干和预期答案".to_owned())?;
        for (label, field, limit) in [
            ("题名", &mut q.name, 64),
            ("题干", &mut q.prompt, 4000),
            ("预期答案", &mut q.answer, 256),
        ] {
            *field = field.trim().to_owned();
            if field.is_empty() || field.chars().count() > limit || field.contains('\0') {
                return Err(format!("{label}须为 1 到 {limit} 个有效字符"));
            }
        }
        Ok(Some(q))
    }
}

pub(super) fn prompt(question: Option<&CustomQuestion>) -> String {
    match question {
        Some(q) => format!("{}\n\n只回复最终答案，不要解释。", q.prompt),
        None => CANDY_PROMPT.to_owned(),
    }
}

fn candy_answer(text: &str) -> bool {
    // A standalone 21 in the working is insufficient. Accept a short final answer.
    let last = text.trim().lines().next_back().unwrap_or_default().trim();
    let Some((prefix, suffix)) = last.split_once("21") else {
        return false;
    };
    matches!(
        prefix.trim_matches([' ', '*', '`', ':', '：']),
        "" | "答案"
            | "答案是"
            | "答案为"
            | "最终答案"
            | "最终答案是"
            | "最终答案为"
            | "最少取出"
            | "最少需要取出"
    ) && matches!(
        suffix.trim_matches([' ', '*', '`', '。', '.']),
        "" | "个" | "颗" | "个糖果" | "颗糖果"
    )
}

/// `audio` is the passing audio probe's detail, kept so the result still says what was heard.
pub(super) fn grade(question: Option<&CustomQuestion>, reply: &Value, audio: &str) -> ProbeOutcome {
    let name = question.map_or("糖果题", |q| q.name.as_str());
    let detail = format!("音频通过 · {name}");
    let status = reply["status"].as_u64().unwrap_or_default();
    let text = reply["text"].as_str().unwrap_or_default().trim();
    if reply["ok"] != true || !(200..300).contains(&status) || text.is_empty() {
        let reason = match status {
            0 => "超时或请求失败".to_owned(),
            200..=299 => "响应异常、不完整或无最终答案".to_owned(),
            _ => format!("HTTP {status}"),
        };
        return ProbeOutcome::TransientError {
            error: format!("{detail}未确定（{reason}）"),
            retryable: false,
            is_busy: false,
        };
    }
    let correct = match question {
        Some(q) => text == q.answer,
        None => candy_answer(text),
    };
    if correct {
        ProbeOutcome::Normal {
            detail: format!("{detail}通过 · {audio}"),
        }
    } else {
        ProbeOutcome::Degraded {
            detail: format!("{detail}答错 · {audio}"),
        }
    }
}

#[test]
fn candy_requires_a_standalone_final_answer() {
    for answer in [
        "21",
        " 21\n",
        "最终答案：**21** 颗。",
        "推理略\n答案为 21 个糖果",
    ] {
        assert!(candy_answer(answer), "{answer}");
    }
    for answer in [
        "121",
        "210",
        "21.5",
        "-21",
        "21 或 22",
        "21\n答案是 22",
        "先假设21",
        "",
    ] {
        assert!(!candy_answer(answer), "{answer}");
    }
}
