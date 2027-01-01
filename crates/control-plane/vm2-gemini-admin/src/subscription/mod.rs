pub mod core;
pub mod tokens;

pub use core::{GeminiCragSubscription, PackageAuthority, PackageTrust};

use crate::error::PanelError;

pub type GResult<T> = Result<T, PanelError>;

pub fn gfail(code: &str, status: u16) -> PanelError {
    let message = crate::gemini_host::license_messages::license_message(code).unwrap_or(code);
    crate::gemini_host::GeminiError::with_message(code, status, message).into()
}
