//! Pure (0 IO) Gemini model policy, model IDs, catalog helpers and admin test-chat loopback
//! payload builder, decoupled from the inference dataplane.

pub mod catalog;
pub mod js;
pub mod jsre;
pub mod loopback;
pub mod model_ids;
pub mod policy;
pub mod quota_admission;
