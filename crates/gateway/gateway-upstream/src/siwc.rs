use async_trait::async_trait;
use http::StatusCode;

/// Short-lived SIWC material needed for one official Responses request.
///
/// The access token is deliberately kept outside `gateway-store`, scheduler snapshots, logs and
/// request metadata. The provider owns its refresh and revocation policy.
#[derive(Clone)]
pub struct SiwcRequestCredential {
    pub access_token: String,
    pub proxy_url: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SiwcCredentialError {
    Missing,
    Disabled,
    ReauthRequired,
    Unavailable,
    ProxyRequired,
}

impl SiwcCredentialError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::Missing => "siwc_credential_missing",
            Self::Disabled => "siwc_disabled",
            Self::ReauthRequired => "siwc_reauth_required",
            Self::Unavailable => "siwc_unavailable",
            Self::ProxyRequired => "proxy_required",
        }
    }

    pub const fn status(self) -> StatusCode {
        match self {
            Self::Missing | Self::Disabled | Self::ReauthRequired => StatusCode::FORBIDDEN,
            Self::Unavailable | Self::ProxyRequired => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

#[async_trait]
pub trait SiwcCredentialProvider: Send + Sync {
    async fn credential(&self, vm_id: &str) -> Result<SiwcRequestCredential, SiwcCredentialError>;

    fn report_status(&self, vm_id: &str, status: StatusCode);
}

#[cfg(test)]
mod tests {
    use super::SiwcCredentialError;
    use http::StatusCode;

    #[test]
    fn credential_errors_have_stable_gateway_statuses_and_codes() {
        assert_eq!(
            SiwcCredentialError::Missing.code(),
            "siwc_credential_missing"
        );
        assert_eq!(
            SiwcCredentialError::Disabled.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            SiwcCredentialError::ReauthRequired.status(),
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            SiwcCredentialError::Unavailable.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        assert_eq!(SiwcCredentialError::ProxyRequired.code(), "proxy_required");
    }
}
