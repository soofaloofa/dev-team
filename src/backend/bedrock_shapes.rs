//! Validates the Converse requests the Bedrock backend builds, and the response shapes it
//! parses, against a trimmed copy of the botocore `bedrock-runtime` service model
//! (`tests/fixtures/bedrock_runtime_shapes.json`). Runs `scripts/validate_bedrock_shapes.py`;
//! skipped when python3 is unavailable. The backend only uses the non-streaming Converse
//! operation, so ConverseStream event names and event-stream framing do not apply.
use super::bedrock::*;
use crate::models::Effort;
use crate::types::{Block, Message, Role, ToolSpec};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Command;

fn tool(n: &str) -> ToolSpec {
    ToolSpec {
        name: n.into(),
        description: n.into(),
        input_schema: json!({"type":"object","properties":{"x":{"type":"string"}}}),
    }
}

fn opts(model: &str, e: Option<Effort>, cache: bool) -> RequestOptions {
    RequestOptions {
        effort: e,
        cache,
        info: crate::models::resolve(model, "us-east-1").info,
    }
}

fn convo() -> Vec<Message> {
    let img = crate::computer_use::encode_image("png", &[0x89, b'P', b'N', b'G', 1, 2, 3]);
    vec![
        Message::user_text("hello"),
        Message {
            role: Role::Assistant,
            content: vec![
                Block::Text {
                    text: "calling".into(),
                },
                Block::ToolUse {
                    id: "toolu_01A-b_c".into(),
                    name: "mcp__srv__do_thing".into(),
                    input: json!({"x": 1}),
                },
            ],
        },
        Message {
            role: Role::User,
            content: vec![
                Block::ToolResult {
                    tool_use_id: "toolu_01A-b_c".into(),
                    content: format!("shot{img}"),
                    is_error: false,
                },
                Block::Text {
                    text: "[steer]".into(),
                },
            ],
        },
        Message {
            role: Role::Assistant,
            content: vec![Block::ToolUse {
                id: "t2".into(),
                name: "bash".into(),
                input: json!({}),
            }],
        },
        Message {
            role: Role::User,
            content: vec![Block::ToolResult {
                tool_use_id: "t2".into(),
                content: String::new(),
                is_error: true,
            }],
        },
    ]
}

fn python() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|p| {
        Command::new(p)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

fn case(name: &str, shape: &str, value: Value) -> Value {
    json!({"name": name, "shape": shape, "value": value})
}

#[test]
fn requests_and_responses_match_botocore_model() {
    let Some(py) = python() else {
        eprintln!("python3 not available; skipping botocore shape validation");
        return;
    };
    let root = env!("CARGO_MANIFEST_DIR");
    let msgs = convo();
    let mut specs = vec![tool("echo"), tool("mcp__a__b")];
    specs.extend(crate::tools::builtin::builtin_specs());
    let mut reasoning = HashMap::new();
    reasoning.insert(
        "toolu_01A-b_c".to_string(),
        vec![json!({"reasoningContent": {"reasoningText": {"text": "hmm", "signature": "sig=="}}})],
    );
    let mut cases = Vec::new();
    for (label, o) in [
        ("plain", RequestOptions::default()),
        ("cache", opts("sonnet", None, true)),
        ("thinking", opts("sonnet", Some(Effort::High), true)),
        ("native-effort", opts("opus", Some(Effort::Medium), true)),
    ] {
        let b = build_request_with("sys prompt", &msgs, &specs, 4096, &o, &reasoning);
        cases.push(case(label, "ConverseRequest", b));
    }
    cases.push(case(
        "no-system-no-tools",
        "ConverseRequest",
        build_request("", &[Message::user_text("hi")], &[], 100),
    ));
    cases.push(case(
        "reasoning-replay-none",
        "ConverseRequest",
        build_request_with(
            "s",
            &msgs,
            &[],
            100,
            &RequestOptions::default(),
            &HashMap::new(),
        ),
    ));

    let resp_text = json!({
        "output": {"message": {"role": "assistant", "content": [{"text": "hi"}]}},
        "stopReason": "end_turn",
        "usage": {"inputTokens": 1, "outputTokens": 2, "totalTokens": 3,
                  "cacheReadInputTokens": 0, "cacheWriteInputTokens": 5},
        "metrics": {"latencyMs": 100}
    });
    let resp_tool = json!({
        "output": {"message": {"role": "assistant", "content": [
            {"reasoningContent": {"reasoningText": {"text": "t", "signature": "s"}}},
            {"text": "x"},
            {"toolUse": {"toolUseId": "tooluse_abc-1", "name": "bash", "input": {"command": "ls"}}}
        ]}},
        "stopReason": "tool_use",
        "usage": {"inputTokens": 1, "outputTokens": 2, "totalTokens": 3},
        "metrics": {"latencyMs": 1}
    });
    for (n, r) in [("resp-text", &resp_text), ("resp-tool", &resp_tool)] {
        cases.push(case(n, "ConverseResponse", r.clone()));
        let p = parse_response(r).unwrap();
        assert!(!p.blocks.is_empty());
    }
    let p = parse_response(&resp_tool).unwrap();
    assert_eq!(p.stop_reason, "tool_use");
    assert_eq!(p.reasoning.len(), 1);
    assert!(
        matches!(&p.blocks[1], Block::ToolUse { id, name, .. } if id == "tooluse_abc-1" && name == "bash")
    );
    assert_eq!(
        parse_response(&resp_text).unwrap().usage.cache_write_tokens,
        5
    );

    let dir = tempfile::tempdir().unwrap();
    let cf = dir.path().join("cases.json");
    std::fs::write(&cf, serde_json::to_vec(&cases).unwrap()).unwrap();
    let out = Command::new(py)
        .arg("-I")
        .arg(format!("{root}/scripts/validate_bedrock_shapes.py"))
        .arg(format!("{root}/tests/fixtures/bedrock_runtime_shapes.json"))
        .arg(&cf)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "botocore shape violations:\n{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}
