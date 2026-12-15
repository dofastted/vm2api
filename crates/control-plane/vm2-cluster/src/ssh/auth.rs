//! SSH auth plan (`cluster/ssh-auth.mjs`, Tabby's `authMethodSelection.ts`).
//!
//! The server's remaining methods after each failure decide what is tried next; a configured
//! method the server does not allow is never offered (a password is never sent to a key-only
//! server). Driven by [`AuthPlan::next`] exactly like ssh2 drives `authHandler(methodsLeft,
//! partialSuccess, next)`.

/// One configured method.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthMethod {
    PublicKey {
        key: String,
        passphrase: Option<String>,
    },
    Password(String),
    /// Every prompt is answered with the password.
    KeyboardInteractive(String),
}

impl AuthMethod {
    /// ssh2 / RFC 4252 method name.
    pub fn kind(&self) -> &'static str {
        match self {
            AuthMethod::PublicKey { .. } => "publickey",
            AuthMethod::Password(_) => "password",
            AuthMethod::KeyboardInteractive(_) => "keyboard-interactive",
        }
    }
}

/// Stored credentials (`{ username, authType, password, privateKey, passphrase }`).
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
            if let Some(k) = creds.private_key.as_ref().filter(|k| !k.is_empty()) {
                methods.push(AuthMethod::PublicKey {
                    key: k.clone(),
                    passphrase: creds.passphrase.clone().filter(|p| !p.is_empty()),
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
