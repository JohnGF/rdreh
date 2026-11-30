use rdr_gateway::{
    anthropic_request_to_openai, openai_response_to_anthropic, resolve_explicit_model,
    OpenAiToAnthropicStreamState,
};
use serde_json::json;
use std::collections::HashMap;

#[test]
fn test_anthropic_request_to_openai_full() {
    let anthropic_input = json!({
        "model": "claude-3-5-sonnet-20241022",
        "system": [
            { "type": "text", "text": "You are a senior Rust systems architect." }
        ],
        "messages": [
            {
                "role": "user",
                "content": [
                    { "type": "text", "text": "Inspect the project structure." }
                ]
            },
            {
                "role": "assistant",
                "content": [
                    { "type": "text", "text": "I will execute the ls command." },
                    {
                        "type": "tool_use",
                        "id": "toolu_01_bash",
                        "name": "bash",
                        "input": { "command": "ls -la" }
                    }
                ]
            },
            {
                "role": "user",
                "content": [
                    {
                        "type": "tool_result",
                        "tool_use_id": "toolu_01_bash",
                        "content": "Cargo.toml\nsrc\ntarget",
                        "is_error": false
                    }
                ]
            }
        ],
        "tools": [
            {
                "name": "bash",
                "description": "Execute shell command",
                "input_schema": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" }
                    },
                    "required": ["command"]
                }
            }
        ],
        "max_tokens": 8192,
        "stream": true,
        "temperature": 0.2
    });

    let openai_req = anthropic_request_to_openai(&anthropic_input).expect("Translation failed");

    assert_eq!(openai_req["model"], "claude-3-5-sonnet-20241022");
    assert_eq!(openai_req["stream"], true);
    assert_eq!(openai_req["max_tokens"], 8192);
    assert_eq!(openai_req["temperature"], 0.2);

    let msgs = openai_req["messages"].as_array().expect("messages must be array");
    assert_eq!(msgs.len(), 4);

    // 0: System
    assert_eq!(msgs[0]["role"], "system");
    assert_eq!(msgs[0]["content"], "You are a senior Rust systems architect.");

    // 1: User prompt
    assert_eq!(msgs[1]["role"], "user");
    assert_eq!(msgs[1]["content"], "Inspect the project structure.");

    // 2: Assistant with tool_calls
    assert_eq!(msgs[2]["role"], "assistant");
    assert_eq!(msgs[2]["content"], "I will execute the ls command.");
    let tool_calls = msgs[2]["tool_calls"].as_array().unwrap();
    assert_eq!(tool_calls.len(), 1);
    assert_eq!(tool_calls[0]["id"], "toolu_01_bash");
    assert_eq!(tool_calls[0]["type"], "function");
    assert_eq!(tool_calls[0]["function"]["name"], "bash");
    assert_eq!(tool_calls[0]["function"]["arguments"], "{\"command\":\"ls -la\"}");

    // 3: Tool response
    assert_eq!(msgs[3]["role"], "tool");
    assert_eq!(msgs[3]["tool_call_id"], "toolu_01_bash");
    assert_eq!(msgs[3]["content"], "Cargo.toml\nsrc\ntarget");

    // Tools list
    let tools = openai_req["tools"].as_array().expect("tools must be array");
    assert_eq!(tools.len(), 1);
    assert_eq!(tools[0]["type"], "function");
    assert_eq!(tools[0]["function"]["name"], "bash");
    assert_eq!(tools[0]["function"]["description"], "Execute shell command");
}

#[test]
fn test_openai_unary_to_anthropic_response() {
    let openai_resp = json!({
        "id": "chatcmpl-test-xyz",
        "object": "chat.completion",
        "created": 1729272300,
        "model": "deepseek-chat",
        "choices": [
            {
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "Analysis complete. All 22 tests passed.",
                    "tool_calls": [
                        {
                            "id": "call_git_diff",
                            "type": "function",
                            "function": {
                                "name": "git_diff",
                                "arguments": "{\"cached\":true}"
                            }
                        }
                    ]
                },
                "finish_reason": "tool_calls"
            }
        ],
        "usage": {
            "prompt_tokens": 1240,
            "completion_tokens": 185,
            "total_tokens": 1425
        }
    });

    let anthropic_resp = openai_response_to_anthropic(&openai_resp, "claude-3-5-sonnet-20241022", "trc_abcd_1234");

    assert_eq!(anthropic_resp["id"], "msg_trc_abcd_1234");
    assert_eq!(anthropic_resp["type"], "message");
    assert_eq!(anthropic_resp["role"], "assistant");
    assert_eq!(anthropic_resp["model"], "claude-3-5-sonnet-20241022");
    assert_eq!(anthropic_resp["stop_reason"], "tool_use");

    let content = anthropic_resp["content"].as_array().unwrap();
    assert_eq!(content.len(), 2);
    assert_eq!(content[0]["type"], "text");
    assert_eq!(content[0]["text"], "Analysis complete. All 22 tests passed.");
    assert_eq!(content[1]["type"], "tool_use");
    assert_eq!(content[1]["id"], "call_git_diff");
    assert_eq!(content[1]["name"], "git_diff");
    assert_eq!(content[1]["input"]["cached"], true);

    assert_eq!(anthropic_resp["usage"]["input_tokens"], 1240);
    assert_eq!(anthropic_resp["usage"]["output_tokens"], 185);
}

#[test]
fn test_streaming_sse_tool_call_emission() {
    let mut state = OpenAiToAnthropicStreamState::new("trc_stream_test", "claude-3-5-sonnet");

    // Chunk 1: Text chunk
    let c1 = "data: {\"choices\":[{\"delta\":{\"content\":\"Let me run \"}}]}\n\n";
    let evts1 = state.process_chunk(c1);
    assert!(evts1.iter().any(|e| e.contains("message_start")));
    assert!(evts1.iter().any(|e| e.contains("content_block_start") && e.contains("\"type\":\"text\"")));
    assert!(evts1.iter().any(|e| e.contains("content_block_delta") && e.contains("Let me run ")));

    // Chunk 2: Tool call initiated
    let c2 = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"ls\",\"arguments\":\"\"}}]}}]}\n\n";
    let evts2 = state.process_chunk(c2);
    assert!(evts2.iter().any(|e| e.contains("content_block_stop")));
    assert!(evts2.iter().any(|e| e.contains("content_block_start") && e.contains("\"type\":\"tool_use\"") && e.contains("call_1")));

    // Chunk 3: Tool arguments streamed
    let c3 = "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\"{\\\"dir\\\":\\\"/tmp\\\"}\"}}]}}]}\n\n";
    let evts3 = state.process_chunk(c3);
    assert!(evts3.iter().any(|e| e.contains("input_json_delta") && e.contains("/tmp")));

    // Chunk 4: Stream end
    let c4 = "data: [DONE]\n\n";
    let evts4 = state.process_chunk(c4);
    assert!(evts4.iter().any(|e| e.contains("content_block_stop")));
    assert!(evts4.iter().any(|e| e.contains("message_delta")));
    assert!(evts4.iter().any(|e| e.contains("message_stop")));
}

#[test]
fn test_universal_provider_resolution() {
    let mut creds = HashMap::new();
    creds.insert("CLAUDE_API_KEY".to_string(), "sk-ant-test-key".to_string());
    creds.insert("OPENAI_API_KEY".to_string(), "sk-proj-test-key".to_string());
    creds.insert("OPENROUTER_API_KEY".to_string(), "sk-or-test-key".to_string());

    // 1. Anthropic Direct
    let claude_direct = resolve_explicit_model("claude-3-5-sonnet-20241022", &creds).expect("Claude direct must resolve");
    assert_eq!(claude_direct.provider, "Anthropic Direct");
    assert_eq!(claude_direct.url, "https://api.anthropic.com/v1/messages");

    // 2. OpenAI Direct
    let gpt_direct = resolve_explicit_model("gpt-4o", &creds).expect("GPT direct must resolve");
    assert_eq!(gpt_direct.provider, "OpenAI Direct");
    assert_eq!(gpt_direct.url, "https://api.openai.com/v1/chat/completions");

    // 3. Fallback when keys absent
    let empty_creds = HashMap::new();
    assert!(resolve_explicit_model("claude-3-5-sonnet-20241022", &empty_creds).is_none());
}
