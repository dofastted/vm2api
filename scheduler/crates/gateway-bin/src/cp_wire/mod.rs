//! Control-plane process wiring ported from vm2d `wire/*` onto the shared gateway runtime.
//!
//! - [`notify`]: the `NotifyBackend` (all five channels), the notify monitor ports and its
//!   `notify-monitor` leader job.
//! - [`telegram`]: telegram-client.mjs `sendTelegramMessage`.
//! - [`smtp`]: notify.mjs `sendEmailNotify`.

pub mod notify;
pub mod smtp;
pub mod telegram;
