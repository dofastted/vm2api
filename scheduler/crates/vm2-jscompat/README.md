# vm2-jscompat

JavaScript (V8 / Node 24) semantics for the vm2 Rust rewrite; the public API is listed in
`src/lib.rs`. Shared by every vm2 crate (architecture.md §7.2): code that must produce the same
bytes or decisions as the Node service uses these instead of Rust std equivalents.

Why a custom RegExp engine instead of `regress` (named in architecture.md §3.1): on the same
V8-derived corpus, `regress` 0.12 differed from V8 on 52 of the first 873 patterns' syntax
checks and 35 input runs (Annex B escapes and quantifier braces, non-unicode case folding of
ſ/K/İ, `\u{…}` without `u`, empty-class handling) and hung or exhausted memory on some
backtracking patterns. This engine is checked against V8 on 488k regex checks across three seeds
(matches with every capture span, `split`, `replace` with `$` patterns) plus the review goldens.

## Regex performance (R1b, 12-11)

Same machine, same inputs, `--release` vs Node 24.22.3 (measured in the vm2d source tree; the
bench harness was not migrated into vm2api). Mixed code/chat text; `matchAll` over the
whole input; best of 15 runs. Ratio = ours / V8 (< 1 is faster).

| rule (synthetic, shaped like review rules) | 10 KB | 100 KB | 1 MB |
|---|---|---|---|
| word alternation `\b(?:a|b|c)\s+(?:x|y)\b` /gi | 0.86 | 1.12 | 1.02 |
| phrase with `\s+` /gi | 0.86 | 1.06 | 0.73 |
| CJK alternation + negative lookbehind | 0.64 | 0.73 | 0.41 |
| CJK + negative lookahead | 0.97 | 0.83 | 0.65 |
| lookbehind word guard | 0.31 | 0.33 | 0.48 |
| `[\p{Script=Han}]{4,}\p{P}` /gu | 0.48 | 0.52 | 0.60 |
| `\p{Lu}\p{Ll}+\s+\p{Lu}\p{Ll}+` /giu | 0.28 | 0.30 | 0.31 |
| quote scanner (`[\s\S]*?` alternation, /gm) | 2.38 | 2.42 | 2.68 |
| reminder tag /gi | 1.44 | 1.35 | 1.33 |
| wrapped base64 /gm | 0.69 | 0.98 | 0.92 |
| `\s+` /g | 1.06 | 1.07 | 1.03 |
| negated phrase /gi | 0.48 | 0.47 | 0.53 |
| **production hard rules (27, local, timings only), all together** | **0.33** | **0.32** | **0.38** |
| production hard rules, worst single rule | 1.07 | 1.19 | 1.17 |

Absolute: all 27 production rules over 1 MB take 6.2 ms here (V8 16.1 ms). Before R1b the same
engine was 2.3× V8 on the production set (35.8 ms on 1 MB) and 2.5–6× on most single rules. The
one remaining > 2× case is the multi-branch quote scanner (no common prefix to skip on; 3.5 ms
per MB, run once per document).

What changed (all keep the leftmost match; checked by the goldens): a prefix prefilter (per-offset
sets of the first ≤ 8 characters of every match, scanned with a constant Boyer-Moore-style skip
like V8's lookahead), line-start candidates for a leading `^` under `m`, alternatives skipped
without a choice point when their first-character set cannot match, reused executor buffers and
inline captures. A `regex`-crate fast path was not needed.

## Step budget

`regexp::limit`: per-search step counting; `with_step_limit(RULE_STEP_LIMIT, f)` fails the scope
with `StepLimitExceeded` instead of hanging on catastrophic backtracking (V8 would hang).
`RULE_STEP_LIMIT = 5,000,000 + 10,000 × input length`, ≥ 173× the measured maximum of the review
regexes and production rules (vm2-review DIFFERENCES.md D5). No limit outside a scope.

Golden/bench suites stay in the vm2d source tree and are intentionally not migrated into vm2api.

Known V8 anomaly not reproduced: see `crates/vm2-review/DIFFERENCES.md` (end).
