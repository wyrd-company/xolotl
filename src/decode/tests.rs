use serde_json::{Value, json};

use super::ir::{Block, StopReason, ToolCall, Usage};
use super::*;

fn sse(events: &[Value]) -> String {
    events.iter().map(|e| format!("event: {}\ndata: {e}\n\n", e["type"].as_str().unwrap_or("message"))).collect()
}

fn streamed(wire: Wire, body: &str) -> (ir::Response, Option<(String, String)>) {
    assemble(wire, body.as_bytes(), true)
}

fn whole(wire: Wire, body: Value) -> (ir::Response, Option<(String, String)>) {
    assemble(wire, body.to_string().as_bytes(), false)
}

fn failure(kind: &str, message: &str) -> Option<(String, String)> {
    Some((kind.into(), message.into()))
}

fn call(id: &str, name: &str, arguments: &str) -> Block {
    Block::ToolCall(ToolCall { id: id.into(), name: name.into(), arguments: arguments.into() })
}

#[test]
fn a_responses_stream() {
    let body = sse(&[
        json!({"type": "response.created", "response": {"id": "r"}}),
        json!({"type": "response.output_item.added", "output_index": 0, "item": {"type": "reasoning", "id": "rs_1"}}),
        json!({"type": "response.reasoning_summary_text.delta", "delta": "plan"}),
        json!({"type": "response.output_item.done", "item": {"type": "reasoning", "encrypted_content": "ENC", "summary": [{"type": "summary_text", "text": "plan"}]}}),
        json!({"type": "response.output_item.added", "output_index": 1, "item": {"type": "message", "id": "m1"}}),
        json!({"type": "response.output_text.delta", "delta": "Hel"}),
        json!({"type": "response.output_text.delta", "delta": "lo"}),
        json!({"type": "response.output_item.done", "item": {"type": "message"}}),
        json!({"type": "response.output_item.added", "output_index": 2, "item": {"type": "function_call", "call_id": "call_9", "name": "find"}}),
        json!({"type": "response.function_call_arguments.delta", "delta": "{\"a\":"}),
        json!({"type": "response.function_call_arguments.delta", "delta": "1}"}),
        json!({"type": "response.output_item.done", "item": {"type": "function_call", "arguments": "{\"a\":1}"}}),
        json!({"type": "response.completed", "response": {"status": "completed", "usage": {
            "input_tokens": 100, "input_tokens_details": {"cached_tokens": 40}, "output_tokens": 7, "output_tokens_details": {"reasoning_tokens": 3}}}}),
    ]);
    let (r, error) = streamed(Wire::Responses, &body);
    assert_eq!(error, None);
    assert_eq!(r.blocks, [Block::Reasoning("plan".into()), Block::Text("Hello".into()), call("call_9", "find", "{\"a\":1}")]);
    assert_eq!(r.stop, StopReason::ToolUse);
    assert_eq!(r.usage, Usage { input: 100, output: 7, cache_read: 40, cache_write: 0, reasoning: 3 });
}

#[test]
fn a_responses_body() {
    let (r, error) = whole(
        Wire::Responses,
        json!({
            "status": "incomplete", "incomplete_details": {"reason": "max_output_tokens"}, "error": null,
            "output": [
                {"type": "reasoning", "summary": [], "content": [{"type": "reasoning_text", "text": "why"}]},
                {"type": "message", "content": [{"type": "output_text", "text": "Hi"}, {"type": "refusal", "refusal": " no"}, {"type": "other", "text": "x"}]},
                {"type": "custom_tool_call", "call_id": "c", "name": "edit", "input": "patch"},
                {"type": "web_search_call"},
            ],
        }),
    );
    assert_eq!(error, None);
    assert_eq!(r.blocks, [Block::Reasoning("why".into()), Block::Text("Hi no".into()), call("c", "edit", "{\"input\":\"patch\"}")]);
    assert_eq!(r.stop, StopReason::MaxTokens);
}

#[test]
fn a_messages_stream() {
    let body = sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 10, "cache_read_input_tokens": 90, "cache_creation_input_tokens": 5, "output_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": ""}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": "hmm"}}),
        json!({"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "SIG"}}),
        json!({"type": "content_block_stop", "index": 0}),
        json!({"type": "content_block_start", "index": 1, "content_block": {"type": "server_tool_use", "id": "s", "name": "web_search"}}),
        json!({"type": "content_block_delta", "index": 1, "delta": {"type": "input_json_delta", "partial_json": "{}"}}),
        json!({"type": "content_block_stop", "index": 1}),
        json!({"type": "content_block_start", "index": 2, "content_block": {"type": "tool_use", "id": "toolu_1", "name": "edit", "input": {}}}),
        json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "{\"input\":"}}),
        json!({"type": "content_block_delta", "index": 2, "delta": {"type": "input_json_delta", "partial_json": "\"p\"}"}}),
        json!({"type": "content_block_stop", "index": 2}),
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use"}, "usage": {"output_tokens": 30}}),
        json!({"type": "message_stop"}),
    ]);
    let (r, error) = streamed(Wire::Messages, &body);
    assert_eq!(error, None);
    assert_eq!(
        r.blocks,
        [Block::Reasoning("hmm".into()), call("toolu_1", "edit", "{\"input\":\"p\"}")],
        "the server tool block is skipped"
    );
    assert_eq!(r.stop, StopReason::ToolUse);
    assert_eq!(r.usage, Usage { input: 105, output: 30, cache_read: 90, cache_write: 5, reasoning: 0 });
}

#[test]
fn a_messages_body() {
    let (r, error) = whole(
        Wire::Messages,
        json!({
            "content": [
                {"type": "thinking", "thinking": "hmm", "signature": "SIG"}, {"type": "redacted_thinking", "data": "D"},
                {"type": "text", "text": "Hi there"}, {"type": "server_tool_use", "id": "s", "name": "web_search"},
                {"type": "tool_use", "id": "t", "name": "f", "input": {"x": 1}},
            ],
            "stop_reason": "max_tokens", "usage": {"input_tokens": 3, "output_tokens": 4},
        }),
    );
    assert_eq!(error, None);
    assert_eq!(
        r.blocks,
        [Block::Reasoning("hmm".into()), Block::Reasoning(String::new()), Block::Text("Hi there".into()), call("t", "f", "{\"x\":1}")]
    );
    assert_eq!((r.stop, r.usage.input, r.usage.output), (StopReason::MaxTokens, 3, 4));
}

#[test]
fn a_chat_stream_with_interleaved_tool_calls() {
    let chunks = [
        json!({"choices": [{"index": 0, "delta": {"role": "assistant", "reasoning_content": "think"}}]}),
        json!({"choices": [{"index": 0, "delta": {"content": "Hi"}}]}),
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [
            {"index": 0, "id": "call_a", "function": {"name": "first", "arguments": ""}},
            {"index": 1, "function": {"name": "second", "arguments": ""}},
        ]}}]}),
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "{\"x\":"}}]}}]}),
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 1, "function": {"arguments": "{\"y\":2}"}}]}}]}),
        json!({"choices": [{"index": 0, "delta": {"tool_calls": [{"index": 0, "function": {"arguments": "1}"}}]}}]}),
        json!({"choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}]}),
        json!({"choices": [], "usage": {"prompt_tokens": 5, "completion_tokens": 6}}),
    ];
    let body: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
    // Some servers end the stream without `[DONE]`.
    for body in [format!("{body}data: [DONE]\n\n"), body] {
        let (r, error) = streamed(Wire::Chat, &body);
        assert_eq!(error, None);
        assert_eq!(
            r.blocks,
            [
                Block::Reasoning("think".into()),
                Block::Text("Hi".into()),
                call("call_a", "first", "{\"x\":1}"),
                call("call_1", "second", "{\"y\":2}"),
            ],
            "a missing id is generated"
        );
        assert_eq!((r.stop, r.usage.input, r.usage.output), (StopReason::ToolUse, 5, 6));
    }
}

#[test]
fn a_chat_body() {
    let content = json!([{"type": "text", "text": "Hi"}, {"type": "refusal", "refusal": " no"}, {"type": "image_url", "image_url": "u"}]);
    let (r, error) = whole(
        Wire::Chat,
        json!({
            "choices": [{"finish_reason": "length", "message": {"reasoning": "think", "content": content,
                "tool_calls": [{"id": "c", "function": {"name": "f", "arguments": "{}"}}]}}],
            "usage": {"prompt_tokens": 5, "completion_tokens": 6, "prompt_tokens_details": {"cached_tokens": 2}},
        }),
    );
    assert_eq!(error, None);
    assert_eq!(r.blocks, [Block::Reasoning("think".into()), Block::Text("Hi no".into()), call("c", "f", "{}")]);
    assert_eq!((r.stop, r.usage.cache_read), (StopReason::MaxTokens, 2));
}

#[test]
fn failures_in_a_stream_keep_what_arrived() {
    let started = [
        json!({"type": "response.output_item.added", "item": {"type": "message"}}),
        json!({"type": "response.output_text.delta", "delta": "par"}),
    ];
    let (r, error) = streamed(Wire::Responses, &sse(&started));
    assert_eq!(r.blocks, [Block::Text("par".into())]);
    assert_eq!(error, failure("api_error", "upstream stream ended before the response completed"));

    let failed = json!({"type": "response.failed", "response": {"error": {"code": "server_error", "message": "boom"}}});
    let (r, error) = streamed(Wire::Responses, &sse(&[started[0].clone(), started[1].clone(), failed]));
    assert_eq!((r.blocks.len(), error), (1, failure("server_error", "boom")));

    let error_event = json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}});
    assert_eq!(streamed(Wire::Messages, &sse(&[error_event])).1, failure("overloaded_error", "busy"));
    let too_long = "data: {\"error\":{\"type\":\"invalid_request_error\",\"code\":\"context_length_exceeded\",\"message\":\"long\"}}\n\n";
    assert_eq!(streamed(Wire::Chat, too_long).1, failure("context_length_exceeded", "long"));
}

#[test]
fn failures_in_a_successful_body() {
    for (wire, body, want) in [
        (Wire::Responses, json!({"status": "failed", "error": {"code": "server_error", "message": "m"}}), failure("server_error", "m")),
        (Wire::Responses, json!({"status": "failed", "output": []}), failure("api_error", "upstream response failed")),
        (Wire::Chat, json!({"error": {"type": "x", "message": "m"}}), failure("x", "m")),
        (
            Wire::Messages,
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
            failure("overloaded_error", "busy"),
        ),
    ] {
        assert_eq!(whole(wire, body), (ir::Response::default(), want));
    }
    assert!(assemble(Wire::Chat, b"<html>", false).1.unwrap().1.starts_with("invalid JSON"));
}

#[test]
fn the_error_of_a_refused_request() {
    let read = |status: u16, body: &str| upstream_error(StatusCode::from_u16(status).unwrap(), body.as_bytes());
    let own = |kind: &str, message: &str| (kind.to_string(), message.to_string());
    assert_eq!(read(429, r#"{"error":{"type":"usage_limit_reached","message":"slow down"}}"#), own("usage_limit_reached", "slow down"));
    assert_eq!(
        read(400, r#"{"error":{"type":"invalid_request_error","code":"context_length_exceeded","message":"long"}}"#),
        own("context_length_exceeded", "long")
    );
    assert_eq!(read(503, ""), own("api_error", "Service Unavailable"));
    assert_eq!(read(401, "denied"), own("authentication_error", "denied"));
}

#[test]
fn a_far_messages_block_index_costs_nothing() {
    let body = sse(&[
        json!({"type": "message_start", "message": {"usage": {"input_tokens": 1}}}),
        json!({"type": "content_block_start", "index": 1_000_000_000_000u64, "content_block": {"type": "text", "text": ""}}),
        json!({"type": "content_block_delta", "index": 1_000_000_000_000u64, "delta": {"type": "text_delta", "text": "far"}}),
    ]);
    assert_eq!(streamed(Wire::Messages, &body).0.blocks, [Block::Text("far".into())]);
}
