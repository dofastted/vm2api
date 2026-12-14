//! vm2 request review, ported from the Node fork (pure computation; no network, database or
//! judge calls). See README.md in this crate for the stage map and the interfaces the
//! orchestration package needs, and DIFFERENCES.md for every intended deviation from Node.

pub mod case_features;
pub mod distill;
pub mod document;
pub mod hard;
pub mod incremental;
pub mod jev;
mod js;
pub mod node_consts;
pub mod node_consts_ext;
pub mod persona;
pub mod prepare;
pub mod refusal;
pub mod request_purpose;
pub mod sensitive;
pub mod session_title;
pub mod shadow_context;
pub mod shadow_distill;
