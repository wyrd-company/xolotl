//! OpenAI Responses (`/v1/responses`) responses, JSON and streamed.

use serde_json::{Value, json};

use super::Decoder;
use super::ir::{Block, Emitter, Event, Response, Start, StopReason, ToolCall, Usage};
use super::sse::SseEvent;

/// A free-form (`custom`) tool takes one string, which is read as this single
/// argument of a function.
const CUSTOM_INPUT: &str = "input";

fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(parts) => parts.iter().filter_map(|p| p.get("text").and_then(Value::as_str)).collect::<Vec<_>>().join(""),
        _ => String::new(),
    }
}

/// The text of a message's `content`: text and refusal parts.
fn message_text(v: Option<&Value>) -> String {
    match v {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| match p.get("type").and_then(Value::as_str)? {
                "input_text" | "output_text" | "text" => p.get("text").and_then(Value::as_str),
                "refusal" => p.get("refusal").and_then(Value::as_str),
                _ => None,
            })
            .collect(),
        _ => String::new(),
    }
}

fn summary_text(item: &Value) -> String {
    item.get("summary")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|p| p.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n\n")
}

fn read_usage(v: &Value) -> Usage {
    let n = |p: &str| v.pointer(p).and_then(Value::as_u64).unwrap_or(0);
    Usage {
        input: n("/input_tokens"),
        output: n("/output_tokens"),
        cache_read: n("/input_tokens_details/cached_tokens"),
        cache_write: 0,
        reasoning: n("/output_tokens_details/reasoning_tokens"),
    }
}

/// Stop reason of a finished response object.
fn stop_of(resp: &Value, saw_tool_call: bool) -> StopReason {
    match resp.pointer("/incomplete_details/reason").and_then(Value::as_str) {
        Some("max_output_tokens") => StopReason::MaxTokens,
        Some("content_filter") => StopReason::ContentFilter,
        _ if saw_tool_call => StopReason::ToolUse,
        _ => StopReason::End,
    }
}

/// One output item as a block; `None` for items with no counterpart.
fn decode_output_item(item: &Value) -> Option<Block> {
    let s = |k: &str| item.get(k).and_then(Value::as_str).unwrap_or_default().to_string();
    match item.get("type").and_then(Value::as_str)? {
        "message" => Some(Block::Text(message_text(item.get("content")))),
        "reasoning" => {
            let mut text = summary_text(item);
            if text.is_empty() {
                text = text_of(item.get("content").unwrap_or(&Value::Null));
            }
            Some(Block::Reasoning(text))
        }
        "function_call" => Some(Block::ToolCall(ToolCall { id: s("call_id"), name: s("name"), arguments: s("arguments") })),
        "custom_tool_call" => {
            Some(Block::ToolCall(ToolCall { id: s("call_id"), name: s("name"), arguments: json!({CUSTOM_INPUT: s("input")}).to_string() }))
        }
        _ => None,
    }
}

/// A response object that failed despite a successful HTTP status.
pub fn failure(v: &Value) -> Option<(String, String)> {
    let error = v.get("error").filter(|e| e.is_object());
    if v.get("status").and_then(Value::as_str) != Some("failed") && error.is_none() {
        return None;
    }
    let e = error.unwrap_or(&Value::Null);
    let kind = e.get("code").or_else(|| e.get("type")).and_then(Value::as_str).unwrap_or("api_error");
    Some((kind.to_string(), e.get("message").and_then(Value::as_str).unwrap_or("upstream response failed").to_string()))
}

pub fn decode_response(v: &Value) -> Response {
    let blocks: Vec<Block> = v.get("output").and_then(Value::as_array).into_iter().flatten().filter_map(decode_output_item).collect();
    let saw_tool_call = blocks.iter().any(|b| matches!(b, Block::ToolCall(_)));
    Response { blocks, stop: stop_of(v, saw_tool_call), usage: v.get("usage").map(read_usage).unwrap_or_default() }
}

/// Responses stream events -> [`Event`]s.
#[derive(Default)]
pub struct StreamDecoder {
    em: Emitter,
    /// The open item: its type and whether any delta for it arrived.
    open: Option<(String, bool)>,
    saw_tool_call: bool,
}

impl StreamDecoder {
    /// Content of a finished item, for items whose deltas never came.
    fn fill_from_done(&mut self, item: &Value) {
        match decode_output_item(item) {
            Some(Block::Text(t)) => self.em.delta(&t),
            Some(Block::Reasoning(r)) => self.em.delta(&r),
            Some(Block::ToolCall(c)) => self.em.delta(&c.arguments),
            None => {}
        }
    }
}

impl Decoder for StreamDecoder {
    fn feed(&mut self, ev: &SseEvent) -> Vec<Event> {
        let Some(v) = ev.json() else { return Vec::new() };
        let s = |p: &str| v.pointer(p).and_then(Value::as_str).unwrap_or_default();
        let kind = s("/type");
        match kind {
            "response.output_item.added" => {
                let item_type = s("/item/type");
                let start = match item_type {
                    "message" => Some(Start::Text),
                    "reasoning" => Some(Start::Reasoning),
                    "function_call" | "custom_tool_call" => {
                        self.saw_tool_call = true;
                        Some(Start::ToolCall { id: s("/item/call_id").to_string(), name: s("/item/name").to_string() })
                    }
                    _ => None,
                };
                if let Some(start) = start {
                    self.em.start(start);
                    self.open = Some((item_type.to_string(), false));
                }
            }
            "response.output_text.delta"
            | "response.refusal.delta"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_text.delta"
            | "response.function_call_arguments.delta" => {
                if let Some((_, seen)) = &mut self.open {
                    *seen = true;
                    self.em.delta(s("/delta"));
                }
            }
            "response.reasoning_summary_part.added" => {
                if v.get("summary_index").and_then(Value::as_u64).unwrap_or(0) > 0 {
                    self.em.delta("\n\n");
                }
            }
            "response.output_item.done" => {
                if let Some((item_type, seen)) = self.open.take() {
                    let item = v.get("item").cloned().unwrap_or(Value::Null);
                    // Custom tool input is raw text; it is wrapped as JSON arguments once complete.
                    if !seen || item_type == "custom_tool_call" {
                        self.fill_from_done(&item);
                    }
                    self.em.stop();
                }
            }
            "response.completed" | "response.incomplete" | "response.done" => {
                let resp = v.get("response").cloned().unwrap_or(Value::Null);
                let usage = resp.get("usage").map(read_usage).unwrap_or_default();
                self.em.finish(stop_of(&resp, self.saw_tool_call), usage);
            }
            "response.failed" => {
                let e = v.pointer("/response/error").cloned().unwrap_or(Value::Null);
                let code = e.get("code").and_then(Value::as_str).unwrap_or("api_error");
                self.em.error(code, e.get("message").and_then(Value::as_str).unwrap_or("upstream response failed"));
            }
            "error" => {
                let code = v
                    .get("code")
                    .and_then(Value::as_str)
                    .or_else(|| v.pointer("/error/type").and_then(Value::as_str))
                    .unwrap_or("api_error");
                let msg = v
                    .get("message")
                    .and_then(Value::as_str)
                    .or_else(|| v.pointer("/error/message").and_then(Value::as_str))
                    .unwrap_or("upstream error");
                self.em.error(code, msg);
            }
            _ => {}
        }
        self.em.take()
    }

    fn end(&mut self) -> Vec<Event> {
        self.em.end();
        self.em.take()
    }
}
