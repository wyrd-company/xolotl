//! Anthropic Messages (`/v1/messages`) responses, JSON and streamed.

use serde_json::Value;

use super::Decoder;
use super::ir::{Block, Emitter, Event, Response, Start, StopReason, ToolCall, Usage};
use super::sse::SseEvent;

fn stop_reason(s: &str) -> StopReason {
    match s {
        "max_tokens" | "model_context_window_exceeded" => StopReason::MaxTokens,
        "tool_use" => StopReason::ToolUse,
        "stop_sequence" => StopReason::StopSequence,
        "refusal" => StopReason::ContentFilter,
        _ => StopReason::End,
    }
}

/// Merge an Anthropic `usage` object; its `input_tokens` excludes cache reads and writes.
fn read_usage(u: &mut Usage, v: &Value) {
    let n = |k: &str| v.get(k).and_then(Value::as_u64);
    if let Some(cr) = n("cache_read_input_tokens") {
        u.cache_read = cr;
    }
    if let Some(cw) = n("cache_creation_input_tokens") {
        u.cache_write = cw;
    }
    if let Some(i) = n("input_tokens") {
        u.input = i + u.cache_read + u.cache_write;
    }
    if let Some(o) = n("output_tokens") {
        u.output = o;
    }
}

/// An error body sent with a successful HTTP status.
pub fn failure(v: &Value) -> Option<(String, String)> {
    (v.get("type").and_then(Value::as_str) == Some("error")).then(|| {
        let s = |p: &str| v.pointer(p).and_then(Value::as_str).unwrap_or_default().to_string();
        (Some(s("/error/type")).filter(|k| !k.is_empty()).unwrap_or_else(|| "api_error".into()), s("/error/message"))
    })
}

pub fn decode_response(v: &Value) -> Response {
    let mut r = Response::default();
    for b in v.get("content").and_then(Value::as_array).into_iter().flatten() {
        let s = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
        r.blocks.push(match b.get("type").and_then(Value::as_str) {
            Some("text") => Block::Text(s("text")),
            Some("thinking" | "redacted_thinking") => Block::Reasoning(s("thinking")),
            Some("tool_use") => {
                let input = b.get("input").map_or_else(|| "{}".to_string(), Value::to_string);
                Block::ToolCall(ToolCall { id: s("id"), name: s("name"), arguments: input })
            }
            _ => continue,
        });
    }
    r.stop = stop_reason(v.get("stop_reason").and_then(Value::as_str).unwrap_or_default());
    if let Some(u) = v.get("usage") {
        read_usage(&mut r.usage, u);
    }
    r
}

/// Anthropic stream events -> [`Event`]s.
#[derive(Default)]
pub struct StreamDecoder {
    em: Emitter,
    /// The indices of the content blocks that are read (server tool
    /// blocks are skipped). A set, as the upstream picks the indices.
    live: std::collections::HashSet<u64>,
    usage: Usage,
    stop: StopReason,
}

impl StreamDecoder {
    fn live(&self, v: &Value) -> bool {
        v.get("index").and_then(Value::as_u64).is_some_and(|i| self.live.contains(&i))
    }
}

impl Decoder for StreamDecoder {
    fn feed(&mut self, ev: &SseEvent) -> Vec<Event> {
        let Some(v) = ev.json() else { return Vec::new() };
        let s = |p: &str| v.pointer(p).and_then(Value::as_str).unwrap_or_default();
        match s("/type") {
            "message_start" => {
                if let Some(u) = v.pointer("/message/usage") {
                    read_usage(&mut self.usage, u);
                }
            }
            "content_block_start" => {
                let index = v.get("index").and_then(Value::as_u64).unwrap_or(0);
                let b = v.get("content_block").cloned().unwrap_or(Value::Null);
                let bs = |k: &str| b.get(k).and_then(Value::as_str).unwrap_or_default();
                let live = match bs("type") {
                    "text" => {
                        self.em.start(Start::Text);
                        self.em.delta(bs("text"));
                        true
                    }
                    "thinking" | "redacted_thinking" => {
                        self.em.start(Start::Reasoning);
                        self.em.delta(bs("thinking"));
                        true
                    }
                    "tool_use" => {
                        self.em.start(Start::ToolCall { id: bs("id").to_string(), name: bs("name").to_string() });
                        true
                    }
                    _ => false,
                };
                if live {
                    self.live.insert(index);
                } else {
                    self.live.remove(&index);
                }
            }
            "content_block_delta" if self.live(&v) => match s("/delta/type") {
                "text_delta" => self.em.delta(s("/delta/text")),
                "thinking_delta" => self.em.delta(s("/delta/thinking")),
                "input_json_delta" => self.em.delta(s("/delta/partial_json")),
                _ => {}
            },
            "content_block_stop" if self.live(&v) => self.em.stop(),
            "message_delta" => {
                if let Some(r) = v.pointer("/delta/stop_reason").and_then(Value::as_str) {
                    self.stop = stop_reason(r);
                }
                if let Some(u) = v.get("usage") {
                    read_usage(&mut self.usage, u);
                }
            }
            "message_stop" => self.em.finish(self.stop, self.usage),
            "error" => self.em.error(s("/error/type"), s("/error/message")),
            _ => {}
        }
        self.em.take()
    }

    fn end(&mut self) -> Vec<Event> {
        self.em.end();
        self.em.take()
    }
}
