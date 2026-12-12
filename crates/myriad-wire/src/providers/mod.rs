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
