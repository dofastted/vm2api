//! Translation failure codes (`translation_*`), shared by the engine, the provider client and the
//! panel. Ported from upstream PR #4058 `current-prompt.mjs` (`TranslationError`).
//!
//! `code` is the stable class (policy, logs, panel); `reason` narrows validation failures
//! (`translation_invalid` only — every other code repeats itself as the reason).

use std::fmt;

/// A translation failure.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TranslationError {
    pub code: &'static str,
    pub reason: &'static str,
}

impl TranslationError {
    pub const INVALID: &'static str = "translation_invalid";
    pub const UNKNOWN: &'static str = "translation_unknown";

    /// `new TranslationError(code)`.
    pub const fn new(code: &'static str) -> Self {
        Self { code, reason: code }
    }

    /// `new TranslationError('translation_invalid', reason)`.
    pub const fn invalid(reason: &'static str) -> Self {
        Self {
            code: Self::INVALID,
            reason,
        }
    }

    /// Operator or client faults stay closed under every failure policy. Everything else is a
    /// translation quality or availability fault that may degrade to the original prompt
    /// (`on_failure = forward`).
    pub fn is_closed(&self) -> bool {
        matches!(
            self.code,
            "translation_bad_config"
                | "translation_bad_key"
                | "translation_key_missing"
                | "translation_key_locked"
                | "translation_encryption_required"
                | "translation_auth"
                | "translation_cancelled"
        )
    }
    /// `code === 'translation_invalid'`.
    pub fn is_invalid(&self) -> bool {
        self.code == Self::INVALID
    }
}

/// `new TranslationError()`: an unexpected failure of unknown origin.
impl Default for TranslationError {
    fn default() -> Self {
        Self::invalid(Self::UNKNOWN)
    }
}

impl fmt::Display for TranslationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_invalid() {
            write!(f, "{}: {}", self.code, self.reason)
        } else {
            f.write_str(self.code)
        }
    }
}

impl std::error::Error for TranslationError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_invalid_with_unknown_reason() {
        let e = TranslationError::default();
        assert_eq!(e.code, "translation_invalid");
        assert_eq!(e.reason, "translation_unknown");
    }

    #[test]
    fn reason_defaults_to_the_code_except_for_validation_failures() {
        let e = TranslationError::new("translation_timeout");
        assert_eq!(e.reason, "translation_timeout");
        let v = TranslationError::invalid("translation_marker");
        assert_eq!(v.code, "translation_invalid");
        assert_eq!(v.reason, "translation_marker");
    }

    #[test]
    fn only_operator_and_client_faults_are_closed() {
        for code in [
            "translation_bad_config",
            "translation_bad_key",
            "translation_key_missing",
            "translation_key_locked",
            "translation_encryption_required",
            "translation_auth",
            "translation_cancelled",
        ] {
            assert!(TranslationError::new(code).is_closed(), "{code}");
        }
        for code in [
            "translation_timeout",
            "translation_unavailable",
            "translation_rate_limit",
            "translation_redaction_blocked",
        ] {
            assert!(!TranslationError::new(code).is_closed(), "{code}");
        }
        assert!(!TranslationError::default().is_closed());
        assert!(!TranslationError::invalid("translation_negation").is_closed());
    }
}
