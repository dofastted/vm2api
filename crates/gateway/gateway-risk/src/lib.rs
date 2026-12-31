pub mod afo_policy;
pub mod auto_backfill;
pub mod canary_corpus;
pub mod crag_license;
pub mod error;
pub mod jev_protocol;
pub mod minhash;
pub mod pre_dispatch;
pub mod rules;
pub mod text_prepare;
pub mod traffic_guard;
pub mod vm2_engine;

pub use afo_policy::*;
pub use auto_backfill::*;
pub use canary_corpus::*;
pub use crag_license::*;
pub use error::*;
pub use jev_protocol::*;
pub use minhash::*;
pub use pre_dispatch::*;
pub use rules::*;
pub use text_prepare::*;
pub use traffic_guard::*;
pub use vm2_admission::classify::ClientClass;
pub use vm2_admission::client_release_guard;
pub use vm2_engine::*;
pub use vm2_review::jev::safe_jev_feedback::{FeedbackJsonInput, SafeJevRejectionReport};

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{TimeZone, Utc};
    use compact_str::CompactString;

    #[test]
    fn trusted_downgrade_pool_id_exposes_pool_id() {
        let id = TrustedDowngradePoolId::new(CompactString::const_new("pool-downgrade"));
        assert_eq!(id.as_pool_id().as_str(), "pool-downgrade");
    }

    #[test]
    fn calendar_expiry_clamps_end_of_month_in_utc() {
        // 2026-01-31T12:34:56Z + 1m -> 2026-02-28T12:34:56Z
        let jan31 = Utc
            .with_ymd_and_hms(2026, 1, 31, 12, 34, 56)
            .unwrap()
            .timestamp();
        let feb28 = Utc
            .with_ymd_and_hms(2026, 2, 28, 12, 34, 56)
            .unwrap()
            .timestamp();
        assert_eq!(calendar_expiry(jan31, "1m"), Some(feb28));

        // 2024-01-31T00:00:00Z + 1m -> 2024-02-29T00:00:00Z (leap year)
        let leap_jan31 = Utc
            .with_ymd_and_hms(2024, 1, 31, 0, 0, 0)
            .unwrap()
            .timestamp();
        let leap_feb29 = Utc
            .with_ymd_and_hms(2024, 2, 29, 0, 0, 0)
            .unwrap()
            .timestamp();
        assert_eq!(calendar_expiry(leap_jan31, "1m"), Some(leap_feb29));
        assert_eq!(calendar_expiry(jan31, "bad"), None);
    }
}
