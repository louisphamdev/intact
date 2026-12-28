//! The upstream table. A class B provider has a documented API and is reached with a plain credential. A class A
//! provider impersonates a real tool, so it is only added once that tool's traffic has been captured and the
//! exact headers are known.

mod def;
pub(crate) mod go_url;
mod registry;

pub use def::*;
#[doc(hidden)]
pub use go_url::http_url;
pub use registry::*;
