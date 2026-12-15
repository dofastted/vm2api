//! vm2 model catalog (package CATALOG): the production `ModelCatalog` behind the panel's P10
//! model-policy routes, and the single live copy of the Claude / Gemini model policy documents.

pub mod claude;
pub mod gemini;
pub mod gemini_policy;
pub mod js;
pub mod store;

pub use store::{Live, MemorySettings, PolicySettings, PolicyStore, Which};
