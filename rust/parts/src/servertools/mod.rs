//! Emulates the tools Anthropic runs on its own servers, for a model that is not Claude's: the MCP connector, tool
//! search and web fetch. A model asks for one as it asks for any tool; intact runs it, gives the model the result
//! and calls it again, then answers the client with the blocks Anthropic's API would have produced.

mod entities;
mod fetch;
mod fixed;
mod html;
mod json;
mod mcp;
mod plan;
mod sse;
mod toolsearch;

pub use fetch::{FetchConfig, FetchError, Fetched, check_url, fetch, html_to_text, media_type, public_ip, textual};
pub use fixed::fill_client_tools;
pub use mcp::{Mcp, McpTool};
pub use plan::*;
pub use sse::message_sse;
pub use toolsearch::{DEFAULT_HITS, SearchError, Searchable, bm25_search, regex_search, searchable_of};
