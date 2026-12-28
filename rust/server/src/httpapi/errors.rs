//! The errors that intact raises itself. On /v1 each one leaves in the envelope of the API that the caller
//! speaks. The dashboard and the management routes keep {"error": "<message>"}.

use serde_json::json;

use super::http::Writer;
use intact_core::gojson;
use intact_translate::{ANTHROPIC, anthropic_error_type};

impl Writer {
    /// Replies with a JSON body that never names a credential.
    pub async fn error(&mut self, status: u16, message: &str) {
        self.api_error(status, "", "", message).await;
    }

    /// `code` and `param` are optional fields of OpenAI; the envelope of Anthropic has none.
    pub async fn api_error(&mut self, status: u16, code: &str, param: &str, message: &str) {
        let body = if self.shape.is_empty() {
            json!({"error": message})
        } else if self.shape == ANTHROPIC {
            json!({"type": "error", "error": {"type": anthropic_error_type(status, ""), "message": message}})
        } else {
            let (kind, code) = match status {
                429 => ("requests", if code.is_empty() { "rate_limit_exceeded" } else { code }),
                401 => ("invalid_request_error", if code.is_empty() { "invalid_api_key" } else { code }),
                500.. => ("server_error", code),
                _ => ("invalid_request_error", code),
            };
            let or_null = |text: &str| if text.is_empty() { json!(null) } else { json!(text) };
            json!({"error": {"message": message, "type": kind, "param": or_null(param), "code": or_null(code)}})
        };
        self.set("Content-Type", "application/json");
        self.write_header(status);
        let _ = self.write(&gojson::marshal(&body)).await;
    }
}
