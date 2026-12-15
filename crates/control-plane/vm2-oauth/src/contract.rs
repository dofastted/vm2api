//! Public OAuth protocol constants (oauth/oauth-contract.mjs, oauth-auth-url.mjs). Deliberately no token
//! endpoint here: vm2d never builds a request to it (the Go helpers own that URL).

pub const CLIENT_ID: &str = "9d1c250a-e61b-44d9-88ed-5944d1962f5e";
pub const REDIRECT_URI: &str = "https://platform.claude.com/oauth/code/callback";
pub const CAI_AUTHORIZE_URL: &str = "https://claude.com/cai/oauth/authorize";
pub const FULL_OAUTH_SCOPE: &str =
    "user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
/// Browser consent links carry `org:create_api_key` ahead of the full set (official `ALL_OAUTH_SCOPES`).
pub const BROWSER_OAUTH_SCOPE: &str = "org:create_api_key user:profile user:inference user:sessions:claude_code user:mcp_servers user:file_upload";
pub const INFERENCE_ONLY_SCOPE: &str = "user:inference";
/// Per-request ceiling for each exchange hop.
pub const OAUTH_REQUEST_TIMEOUT_MS: u64 = 60_000;
