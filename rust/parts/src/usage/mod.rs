//! Extracts token counts from a provider response body. It reads the response only to record a number; it never
//! changes the bytes that reach the caller. It understands both field vocabularies (OpenAI prompt/completion,
//! Anthropic input/output) and both shapes (a plain JSON body and a Server-Sent-Events stream).

mod parse;

pub use parse::*;
