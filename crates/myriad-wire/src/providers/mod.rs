//! Concrete provider backends.

use crate::protocol::StreamEvent;

fn complete_thinking(text: &mut String) -> Option<StreamEvent> {
    (!text.is_empty()).then(|| StreamEvent::ThinkingBlockComplete {
        text: std::mem::take(text),
        signature: String::new(),
    })
}

pub mod anthropic;
pub mod gemini;
pub mod openai;
pub mod responses;

pub use anthropic::Anthropic;
pub use gemini::Gemini;
pub use openai::OpenAiCompat;
pub use responses::Responses;

#[test]
fn answer_only_keeps_cached_prefix_and_changes_only_tool_selection() {
    use crate::{ChatRequest, Message, ToolSpec};
    use serde_json::json;
    let request = ChatRequest {
        model: "test".into(),
        system: Some("stable".into()),
        messages: vec![Message::user("hello")],
        tools: vec![ToolSpec {
            name: "Read".into(),
            description: "read".into(),
            input_schema: json!({"type":"object"}),
        }],
        session_id: Some("same".into()),
        ..Default::default()
    };
    for (build, key, choice) in [
        (
            openai::build_body as fn(&ChatRequest) -> serde_json::Value,
            "tool_choice",
            json!("none"),
        ),
        (responses::build_body, "tool_choice", json!("none")),
        (anthropic::build_body, "tool_choice", json!({"type":"none"})),
        (
            gemini::build_body,
            "toolConfig",
            json!({"functionCallingConfig":{"mode":"NONE"}}),
        ),
    ] {
        let mut expected = build(&request);
        assert!(expected.get(key).is_none());
        expected[key] = choice;
        assert_eq!(
            expected,
            build(&ChatRequest {
                answer_only: true,
                ..request.clone()
            })
        );
    }
}
