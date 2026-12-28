//! Runs the web searches that a client asks its model for.
//!
//! Claude Code's WebSearch tool does not search: it sends a request that declares Anthropic's hosted tool (type
//! web_search_20250305) and lets Anthropic's servers run the search and answer. No other provider has that tool,
//! so a model behind intact would answer from memory and name sources it never read. intact runs the search
//! itself, gives the model the results, and hands the client the blocks Anthropic would have.

mod request;
#[allow(clippy::module_inception, reason = "one Go file, one module")]
mod websearch;

pub use request::*;
pub use websearch::*;
