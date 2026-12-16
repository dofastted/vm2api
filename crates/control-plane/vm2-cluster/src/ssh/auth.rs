//! SSH auth plan (`cluster/ssh-auth.mjs`, Tabby's `authMethodSelection.ts`).
//!
//! The server's remaining methods after each failure decide what is tried next; a configured
//! method the server does not allow is never offered (a password is never sent to a key-only
//! server). Driven by [`AuthPlan::next`] exactly like ssh2 drives `authHandler(methodsLeft,
//! partialSuccess, next)`.

use crate::ssh::agent_ref::parse_agent_ref;

/// One configured method.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthMethod {
    /// Delegated signing through `/run/vm2api-ssh/<key_id>.sock` (never reads private key bytes).
    Agent { key_id: String },
    Password(String),
    /// Every prompt is answered with the password.
    KeyboardInteractive(String),
}

impl AuthMethod {
    /// ssh2 / RFC 4252 method name.
    pub fn kind(&self) -> &'static str {
        match self {
            AuthMethod::Agent { .. } => "publickey",
            AuthMethod::Password(_) => "password",
            AuthMethod::KeyboardInteractive(_) => "keyboard-interactive",
        }
    }
}

/// Stored credentials (`{ username, authType, password, privateKey, passphrase }`).
/// In `key` mode, `private_key` MUST be a literal `agent:<id>` reference and `passphrase` is NULL.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Credentials {
    pub username: String,
    /// `key` or `password`.
    pub auth_type: String,
    pub password: Option<String>,
    pub private_key: Option<String>,
    pub passphrase: Option<String>,
}

/// `createAuthHandler(creds)` as a state machine.
#[derive(Clone, Debug)]
pub struct AuthPlan {
    remaining: Vec<AuthMethod>,
    allowed: Vec<String>,
    started: bool,
}

impl AuthPlan {
    pub fn new(creds: &Credentials) -> Self {
        let mut methods = Vec::new();
        if creds.auth_type == "key" {
            if let Some(key_id) = creds.private_key.as_deref().and_then(parse_agent_ref) {
                methods.push(AuthMethod::Agent {
                    key_id: key_id.to_owned(),
                });
            }
        }
        if creds.auth_type == "password" {
            if let Some(p) = creds.password.as_ref().filter(|p| !p.is_empty()) {
                methods.push(AuthMethod::Password(p.clone()));
                methods.push(AuthMethod::KeyboardInteractive(p.clone()));
            }
        }
        Self {
            remaining: methods,
            allowed: Vec::new(),
            started: false,
        }
    }

    /// One `authHandler(methodsLeft, partialSuccess, next)` call; `None` = `next(false)`.
    pub fn next(
        &mut self,
        methods_left: Option<&[String]>,
        partial_success: bool,
    ) -> Option<AuthMethod> {
        if self.started {
            // updateAuthPlanAfterFailure: partial-success fallbacks are `() => null` here.
            let _ = partial_success;
            self.allowed = methods_left.map(<[String]>::to_vec).unwrap_or_default();
        } else {
            self.started = true;
            if let Some(m) = methods_left {
                self.allowed = m.to_vec();
            }
        }
        let pick = if self.allowed.is_empty() {
            self.remaining.first().cloned()
        } else {
            self.remaining
                .iter()
                .find(|m| self.allowed.iter().any(|a| a == m.kind()))
                .cloned()
        }?;
        if let Some(i) = self.remaining.iter().position(|m| *m == pick) {
            self.remaining.remove(i);
        }
        Some(pick)
    }
}
