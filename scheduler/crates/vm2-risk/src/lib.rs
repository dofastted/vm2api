//! vm2 risk layer (plan.md R3; architecture.md §4.4, §7.3).
//!
//! Ports of the fork's (2.0.148.2) refusal / ban / cooldown machinery, field for field:
//!
//! - [`fingerprint`]: `refusalFingerprint`, `refusalPreview`, `refusalPromptSignature`, MinHash
//!   similarity and short-ask grams (core/refusal-guard.mjs, core/refusal-similarity.mjs).
//! - [`upstream`]: what counts as an upstream refusal and how an upstream HTTP 400 is classified
//!   (`isUpstreamRefusal`, `upstreamRiskReason`, `classifyUpstream400`, `classifyUpstreamError`).
//! - [`copy`]: client-facing texts and error bodies (`refusalGuardError`, `resolveSessionBlockCopy`,
//!   `policyDisposition` — the `cooldown` disposition Sub2 mirrors onto the user).
//! - [`policy`]: the panel policy (`refusalGuardPolicy`, ban steps, validation).
//! - [`identity`]: the inbound device / machine / session the strikes are counted under.
//! - [`replay400`]: the fork's exact-resend guard that replaces upstream's 10-minute session ban.
//! - [`streamed`]: the mid-stream refusal stamper and the streamed assistant text.
//! - [`index`] / [`writer`]: `RiskIndex` (in-memory, loaded from PostgreSQL, updated after every
//!   committed write) and `RiskWriter` (16 lanes, one subject always on the same lane).
//! - [`gate`]: the gate decisions that read or write risk state (`matchStoredRefusal`,
//!   `activeCooldownBlock`, `storedRefusalBlock`, `commitProtocolBlock`, `rememberRefusal`).
//!
//! Not here: the JEV judge (R4) and the gate orchestration (R5). Upstream's 10-minute caller
//! session ban is deliberately not implemented: the fork never writes or enforces
//! `refusal_session_blocks` on the request path (it uses [`replay400`] instead); the table is only
//! loaded and mirrored for the panel.
//!
//! JavaScript semantics come from `vm2-jscompat`; the refusal text pipeline is `vm2_review::refusal`.

pub mod copy;
pub mod fingerprint;
pub mod gate;
pub mod identity;
pub mod index;
pub mod js;
pub mod policy;
pub mod replay400;
pub mod store;
pub mod streamed;
pub mod upstream;
pub mod writer;
