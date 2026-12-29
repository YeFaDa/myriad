//! Stable built-in prefix with session-discovered extensions appended in discovery order.
use super::*;
impl Agent {
    pub(super) fn discover_tools(&mut self, args: &serde_json::Value) -> LocalToolResult {
        let query = args["query"].as_str().unwrap_or("").to_lowercase();
        let mut names: Vec<_> = self
            .tools
            .catalog()
            .filter(|(t, deferred)| {
                *deferred
                    && self.tool_allowed(&t.name)
                    && format!("{} {}", t.name, t.description)
                        .to_lowercase()
                        .contains(&query)
            })
            .map(|(t, _)| t.name.clone())
            .collect();
        names.sort_by_key(|name| (self.discovered.contains(name), name.clone()));
        names.truncate(8);
        if !names.is_empty() {
            for name in &names {
                if !self.discovered.contains(name) {
                    self.discovered.push(name.clone())
                }
            }
            let discovered = self.discovered.clone();
            let _ = self.session.update_meta(|m| {
                m.discovered_tools = discovered;
            });
        }
        LocalToolResult::ok(format!("Available next round: {names:?}"))
    }

    pub(super) fn request_tools(&self) -> Vec<ToolSpec> {
        let mut specs = vec![];
        let mut extensions = BTreeMap::new();
        let schema = |t: &myriad_tools::ToolSpec| ToolSpec {
            name: t.name.clone(),
            description: t.description.clone(),
            input_schema: t.input_schema.clone(),
        };
        for (spec, deferred) in self.tools.catalog() {
            if !self.tool_schema_allowed(&spec.name) {
                continue;
            }
            if deferred && self.tool_schema_allowed("ToolSearch") {
                extensions.insert(&spec.name, spec);
            } else {
                specs.push(schema(spec));
            }
        }
        if !extensions.is_empty() {
            specs.push(ToolSpec {
                name: "ToolSearch".into(),
                description: "Find MCP tools by name or description substring. Empty query loads up to eight more schemas.".into(),
                input_schema: serde_json::json!({
                    "type":"object",
                    "properties":{"query":{"type":"string"}},
                    "required":["query"]
                }),
            });
        }
        if self.memory.is_some() && self.tool_schema_allowed("memory") {
            let learn = self.memory.as_ref().is_some_and(|m| m.learning());
            specs.push(crate::memory_runtime::spec(learn));
        }
        // Model-driven context management (billion-context style)
        // is one stable meta-tool so it cannot consume several
        // provider tool slots or drift across mode allowlists.
        if self.tool_schema_allowed("context") {
            specs.push(ToolSpec {
                name: "context".into(),
                description: "Manage reversible conversation context. pin/unpin protects/releases one projected message using start. action=fold replaces a projected message range with your summary; action=unfold restores a fold; action=search searches visible and folded history. Fold indices are projected indices and never split tool_call/tool_result pairs.".into(),
                input_schema: serde_json::json!({
                    "type":"object",
                    "properties":{
                        "action":{"type":"string","enum":["fold","unfold","search","pin","unpin"]},
                        "start":{"type":"integer"},
                        "end":{"type":"integer"},
                        "summary":{"type":"string","description":"Faithful summary: decisions, file paths, errors, open threads."},
                        "fold_id":{"type":"string"},
                        "query":{"type":"string"}
                    },
                    "required":["action"]
                }),
            });
        }

        for name in &self.discovered {
            if let Some(spec) = extensions.get(name) {
                specs.push(schema(spec));
            }
        }
        specs
    }
    /// Execute a model-driven context-management tool against the live
    /// compaction index and the active branch history.
    pub(super) fn handle_context_tool(&mut self, arguments: &serde_json::Value) -> LocalToolResult {
        let history = self.session.active_history();
        match arguments.get("action").and_then(serde_json::Value::as_str) {
            Some(action @ ("pin" | "unpin")) => {
                let Some(index) = arguments["start"].as_u64() else {
                    return LocalToolResult::error("start index required");
                };
                match self
                    .compaction
                    .pin(history.len(), index as usize, action == "pin")
                {
                    Ok(()) => LocalToolResult::ok(format!("{action} message {index}")),
                    Err(e) => LocalToolResult::error(e.to_string()),
                }
            }
            Some("fold") => {
                let start = arguments.get("start").and_then(serde_json::Value::as_u64);
                let end = arguments.get("end").and_then(serde_json::Value::as_u64);
                let summary = arguments.get("summary").and_then(serde_json::Value::as_str);
                match (start, end, summary) {
                    (Some(s), Some(e), Some(sum)) => {
                        // The model sees the projected history (folded ranges
                        // compressed to one marker), so its indices are
                        // projected indices and must be translated to raw
                        // history indices before folding.
                        match self.compaction.projected_range_to_raw(
                            history.len(),
                            s as usize,
                            e as usize,
                        ) {
                            Some((raw_start, raw_end)) => {
                                match self.compaction.fold(&history, raw_start, raw_end, sum) {
                                    Ok(id) => LocalToolResult::ok(format!(
                                        "folded projected messages {s}..={e} (raw {raw_start}..={raw_end}) as {id}"
                                    )),
                                    Err(error) => LocalToolResult::error(error.to_string()),
                                }
                            }
                            None => LocalToolResult::error(format!(
                                "context fold indices {s}..={e} are out of range for the {} visible messages",
                                self.compaction.project(&history).len()
                            )),
                        }
                    }
                    _ => LocalToolResult::error("context fold requires start, end and summary"),
                }
            }
            Some("unfold") => match arguments.get("fold_id").and_then(serde_json::Value::as_str) {
                Some(id) => match self.compaction.unfold(id) {
                    Ok(()) => LocalToolResult::ok(format!("unfolded {id}")),
                    Err(error) => LocalToolResult::error(error.to_string()),
                },
                None => LocalToolResult::error("context unfold requires fold_id"),
            },
            Some("search") => match arguments.get("query").and_then(serde_json::Value::as_str) {
                Some(query) => {
                    let hits = self.compaction.search(&history, query);
                    if hits.is_empty() {
                        LocalToolResult::ok("no hits")
                    } else {
                        LocalToolResult::ok(
                            hits.iter()
                                .map(|h| {
                                    format!(
                                        "msg {} fold={} {}",
                                        h.message_index,
                                        h.fold_id.as_deref().unwrap_or("-"),
                                        h.snippet
                                    )
                                })
                                .collect::<Vec<_>>()
                                .join("\n"),
                        )
                    }
                }
                None => LocalToolResult::error("context search requires query"),
            },
            Some(other) => LocalToolResult::error(format!("unknown context action `{other}`")),
            None => LocalToolResult::error("context requires action=fold|unfold|search|pin|unpin"),
        }
    }
}
