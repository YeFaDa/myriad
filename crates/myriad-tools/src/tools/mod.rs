//! The six core tools.

pub mod bash;
pub mod edit;
pub mod glob;
pub mod grep;
pub mod read;
pub mod write;

use crate::registry::Tool;

/// Instantiate the six core tools.
pub fn core_tools() -> Vec<Box<dyn Tool>> {
    vec![
        Box::new(read::Read),
        Box::new(edit::Edit),
        Box::new(write::Write),
        Box::new(bash::Bash),
        Box::new(grep::Grep),
        Box::new(glob::Glob),
    ]
}
