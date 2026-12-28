//! Gates the intact server: a TOTP code and nothing else for a person, and a bearer token for a machine.

mod config;
mod session;
mod totp;

pub use config::*;
pub use totp::validate_secret;
