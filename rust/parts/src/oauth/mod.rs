//! Refreshes an expired OAuth access token with the refresh_token grant. Providers differ in detail, so the caller
//! passes each field and the body encoding. A provider that needs different fields is handled by its own strategy,
//! not by widening this function.

mod refresh;

pub use refresh::*;
