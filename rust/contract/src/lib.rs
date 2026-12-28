//! Contract Lab and the drift observer.
//!
//! A trace has two halves. intact captures what it received and what the upstream answered; llm-switcher uploads
//! what the tool sent and what the tool received. Both are reduced to shapes, records without text, and a diff
//! finds the fields that a converter lost.

mod capture;
mod consumer;
mod diff;
pub mod drift;
mod findings;
mod half;
pub mod json;
mod judge;
mod reduce;
#[cfg(test)]
mod tests;

pub use capture::{Capture, CaptureManager};
pub use consumer::{Alert, Consumer, PolicyInfo};
pub use diff::{Candidate, Mapping, compare_versions, diff};
pub use findings::{REVIEW_WHO, ResolveError, format_change_alert, handle_lost_candidate, new_finding_id, resolve_finding};
pub use half::{
    ConverterFormat, HalfError, HalfPayload, MAX_HALF_BYTES, decompress_half, is_valid_format, is_valid_model_id, is_valid_trace_id,
    validate_switcher_version, validate_tool_version,
};
pub use judge::{Answer, Judge, JudgeManager};
pub use reduce::{Leaf, REDUCER_VERSION, Record, ShapeRecord, reduce};
