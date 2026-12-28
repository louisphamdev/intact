//! Requests and answers between the API shapes, with Chat Completions as the hub.

mod blank;
mod collect;
mod collect_responses;
mod common;
mod compaction;
mod gemini;
mod heal_responses;
mod request;
mod response;
mod response_error;
mod response_stream;
mod responses;
mod responses_answer;
mod responses_client;
mod stream;
mod toolnames;
mod websearch;

pub use blank::{
    without_blank_text, without_duplicate_reasoning, without_nameless_tool_use, without_reasoning_content, without_unsigned_thinking,
};
pub use collect::{OpenAiCollector, collect_openai_stream};
pub use collect_responses::{ResponsesCollector, collect_responses_stream};
pub use common::{ANTHROPIC, ANTIGRAVITY, AnthropicOptions, GEMINI, HubOptions, OPENAI, RESPONSES, Stream};
pub use compaction::{COMPACTION_PREFIX, decode_compaction, encode_compaction, expand_gateway_compactions};
pub use gemini::{
    DUMMY_THOUGHT_SIGNATURE, MAX_GEMINI_OUTPUT_TOKENS, Signatures, clean_gemini_schema, gemini_cut_names, gemini_stream_to_openai,
    openai_to_gemini,
};
pub use heal_responses::heal_responses_call_outputs;
pub use request::{DEFAULT_MAX_TOKENS, anthropic_to_openai_for, anthropic_tool_names, openai_to_anthropic_for, stream};
pub use response::{Reply, anthropic_response_to_openai, estimate_tokens, openai_response_to_anthropic, reply_for};
pub use response_error::{anthropic_error_type, error};
pub use response_stream::{anthropic_stream_to_openai, openai_stream_to_anthropic};
pub use responses::{DEFAULT_INSTRUCTIONS, openai_to_responses, responses_stream_to_openai};
pub use responses_answer::{openai_response_to_responses, openai_stream_to_responses};
pub use responses_client::{
    ToolKind, ToolMeta, ToolMetas, responses_to_openai, responses_to_openai_for, responses_tool_names, responses_tools,
};
pub use toolnames::{MAX_TOOL_NAME, ToolNames, short_tool_name, shorten_chat_tool_names};
pub use websearch::{WebResult, WebSearch};
