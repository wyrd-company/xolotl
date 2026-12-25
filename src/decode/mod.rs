//! Reads whole responses in the LLM wire formats (Anthropic Messages, OpenAI
//! Responses and OpenAI Chat Completions, and Code Assist), JSON or SSE, into
//! one format-neutral [`ir::Response`], for the exchange export.

mod chat;
pub(crate) mod cloudcode;
pub mod ir;
mod messages;
mod responses;
pub mod sse;

use axum::http::StatusCode;
use serde_json::Value;

use crate::catalog::Wire;
use ir::{Collector, Event};
use sse::{SseEvent, SseParser};

trait Decoder {
    fn feed(&mut self, ev: &SseEvent) -> Vec<Event>;
    /// The stream ended.
    fn end(&mut self) -> Vec<Event>;
}

/// Assemble a whole response body, JSON or SSE, in `wire` format into one
/// format-neutral response, with the failure the body reports. A stream that
/// failed or was cut short keeps what arrived before.
pub fn assemble(wire: Wire, body: &[u8], sse: bool) -> (ir::Response, Option<(String, String)>) {
    if !sse {
        return match serde_json::from_slice::<Value>(body) {
            Ok(v) => match decode_json(wire, &v) {
                Ok(r) => (r, None),
                Err(e) => (ir::Response::default(), Some(e)),
            },
            Err(e) => (ir::Response::default(), Some(("api_error".to_string(), format!("invalid JSON: {e}")))),
        };
    }
    let mut decoder: Box<dyn Decoder> = match wire {
        Wire::Messages => Box::<messages::StreamDecoder>::default(),
        Wire::Responses => Box::<responses::StreamDecoder>::default(),
        Wire::Chat => Box::<chat::StreamDecoder>::default(),
    };
    let mut parser = SseParser::default();
    let mut c = Collector::default();
    for ev in parser.feed(body) {
        decoder.feed(&ev).into_iter().for_each(|e| c.push(e));
    }
    for ev in parser.end() {
        decoder.feed(&ev).into_iter().for_each(|e| c.push(e));
    }
    decoder.end().into_iter().for_each(|e| c.push(e));
    c.into_parts()
}

/// A JSON response, or the failure it reports despite a 2xx status.
fn decode_json(wire: Wire, v: &Value) -> Result<ir::Response, (String, String)> {
    let failure = match wire {
        Wire::Messages => messages::failure(v),
        Wire::Responses => responses::failure(v),
        Wire::Chat => chat::failure(v),
    };
    if let Some(f) = failure {
        return Err(f);
    }
    Ok(match wire {
        Wire::Messages => messages::decode_response(v),
        Wire::Responses => responses::decode_response(v),
        Wire::Chat => chat::decode_response(v),
    })
}

/// The error type and message of an upstream error body in any format.
pub fn upstream_error(status: StatusCode, body: &[u8]) -> (String, String) {
    let v: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    let err = v.get("error").unwrap_or(&v);
    let message = err
        .get("message")
        .and_then(Value::as_str)
        .or_else(|| err.as_str())
        .map(str::to_string)
        .unwrap_or_else(|| String::from_utf8_lossy(body).trim().to_string());
    let message = if message.is_empty() { status.canonical_reason().unwrap_or("upstream error").to_string() } else { message };
    let kind = err
        .get("type")
        .or_else(|| err.get("code"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| default_kind(status).to_string());
    let kind = if err.get("code").and_then(Value::as_str).is_some_and(|code| crate::metadata::too_long(code, "")) {
        err["code"].as_str().unwrap().to_string()
    } else {
        kind
    };
    (kind, message)
}

fn default_kind(s: StatusCode) -> &'static str {
    match s.as_u16() {
        401 => "authentication_error",
        403 => "permission_error",
        404 => "not_found_error",
        429 => "rate_limit_error",
        400..=499 => "invalid_request_error",
        _ => "api_error",
    }
}

#[cfg(test)]
mod tests;
