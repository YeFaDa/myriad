//! The core tools.

pub mod apply_patch;
pub mod bash;
pub mod edit;
pub mod glob;
pub mod grep;
pub mod read;
pub mod symbols;
pub mod web_fetch;
pub mod web_search;
pub mod write;

use crate::registry::Tool;

/// Instantiate the core tools.
pub fn core_tools() -> Vec<Box<dyn Tool>> {
    vec![
        Box::new(read::Read),
        Box::new(edit::Edit),
        Box::new(write::Write),
        Box::new(apply_patch::ApplyPatch),
        Box::new(bash::Bash),
        Box::new(grep::Grep),
        Box::new(symbols::Symbols),
        Box::new(glob::Glob),
        Box::new(web_search::WebSearch),
        Box::new(web_fetch::WebFetch),
    ]
}
