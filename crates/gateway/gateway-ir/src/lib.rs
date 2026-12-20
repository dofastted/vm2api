//! `gateway-ir` — Zero-IO, pure-in-memory Canonical Flat Intermediate Representation
//! for the Rust Unified Flat Normalization Gateway.
//!
//! Architecture summary:
//! 1. [`RoutingFacts`] extracts Step 1 routing & risk signals (`system_preview`, `tail_text_8kb` <= 8192B).
//! 2. [`NormalizedFlatRequest`] collapses all 4 inbound wire protocols into a single flat sequence
//!    and enforces the 5 canonical invariants via [`NormalizedFlatRequest::after_parse`].
//! 3. [`AttemptDraft`] + [`AttemptIdMap`] provide O(1) Copy-on-Write isolation and bidirectional
//!    identifier/path/redaction restoration across per-slot or cross-platform failovers.
//! 4. [`FlatTextVisitor`] mutates only writable text slices while shielding code fences (` ``` ` + `` ` ``)
//!    and `<pasted_content id="xxxx">` in a single non-recursive pass.
//! 5. [`FlatStreamEvent`] (17 variants) + [`FlatResultCollector`] guarantee 100% streaming and
//!    non-streaming response symmetry.

pub mod caller_cwd;
pub mod draft;
pub mod facts;
pub mod image_models;
pub mod image_tools;
pub mod invariants;
pub mod model;
pub mod protection;
pub mod stream;
pub mod visitor;

pub use caller_cwd::*;
pub use draft::*;
pub use facts::*;
pub use image_models::*;
pub use image_tools::*;
pub use model::*;
pub use protection::*;
pub use stream::*;
pub use visitor::*;

#[cfg(test)]
mod tests;
