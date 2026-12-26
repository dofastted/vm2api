//! Built-in `claude-translation` plugin: optional translation of the current user turn of requests
//! sent to Claude Code slots, so that code, literals and history reach the model byte-exact.
//! Ported to the Rust gateway from upstream PR #4058 (Node gateway), which adapts
//! `xidongyuandong/claude-code-fanyi` (MIT). The reply translation of #4058 is not part of this
//! crate yet: it needs a response-side hook.
//!
//! | #4058 module | Here | Role |
//! |---|---|---|
//! | `current-prompt.mjs` | [`protect`], [`prompt`] | protect literals, pick the current turn, validate and restore |
//! | `quantities.mjs` | [`quantities`] | number / quantity fidelity check |
//! | `prompt-budget.mjs` | [`budget`], [`provider`] | adaptive time budget, sentence splitting and fan-out |
//! | `fanyi/chinese.mjs` | [`script`] | Simplified <-> Traditional conversion |
//! | `deepseek.mjs` | [`provider`] | OpenAI-compatible translation backend |
//! | `translate.mjs` | [`engine`], [`plugin`] | request state machine, statistics, failure policy, settings |
//!
//! [`memory`] has no counterpart there: it keeps a translated turn translated once it is history.
//!
//! Text is handled as UTF-16 code units with JavaScript semantics ([`vm2_jscompat`]), exactly like
//! the Node implementation, so the ported regular expressions keep their behaviour.

pub mod annotation;
pub mod budget;
pub mod cancel;
pub mod config;
pub mod engine;
pub mod error;
pub mod memory;
pub mod plugin;
pub mod prompt;
pub mod protect;
pub mod provider;
pub mod quantities;
pub mod script;

pub use error::TranslationError;
