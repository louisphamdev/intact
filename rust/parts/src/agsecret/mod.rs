//! Finds the OAuth client secret of the Antigravity app. intact ships no copy: it reads the secret from an
//! installed app, or from the official Linux package that Google publishes. Google refuses the sign-in without it.

#[allow(clippy::module_inception, reason = "one Go file, one module")]
mod agsecret;
mod tar;

pub use agsecret::*;
