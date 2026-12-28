//! Watches the structure of the JSON that passes through intact: what clients send and what providers answer. It
//! learns the field paths of each endpoint and records a change when a field appears, disappears or changes its
//! type, so an operator (or an agent over MCP) can blacklist a new field before a provider starts to refuse it, or
//! see that a provider changed its answer.

mod observer;
pub mod shape;

pub use observer::{Observer, REQUEST, RESPONSE};
