//! Bounded, on-demand Rust syntax index. No macro expansion or type resolution.
use crate::{ToolContext, ToolResult, ToolSpec, registry::Tool};
use serde_json::{Value, json};
use syn::visit::{self, Visit};

pub struct Symbols;

#[async_trait::async_trait]
impl Tool for Symbols {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "Symbols".into(),
            description: "Rust repository map, definitions, references, callers and callees by exact identifier. Syntax matches only, excluding macros and unparseable files. Narrow path for large repos.".into(),
            input_schema: json!({
                "type":"object",
                "properties":{
                    "action":{"type":"string","enum":["map","definitions","references","callers","callees"]},
                    "symbol":{"type":"string"},
                    "path":{"type":"string"}
                },
                "required":["action"]
            }),
        }
    }
    async fn run(&self, ctx: &ToolContext, input: Value) -> ToolResult {
        let ctx = ctx.clone();
        match tokio::task::spawn_blocking(move || scan(&ctx, &input)).await {
            Ok(Ok(out)) => ToolResult::ok(out),
            Ok(Err(e)) => ToolResult::error(e.to_string()),
            Err(e) => ToolResult::error(e.to_string()),
        }
    }
}

struct Index<'a> {
    action: &'a str,
    symbol: &'a str,
    file: String,
    caller: String,
    rows: Vec<String>,
}
impl Index<'_> {
    fn record(&mut self, id: &syn::Ident, kind: &str) {
        if self.rows.len() >= 150 {
            return;
        }
        let hit = match self.action {
            "map" => kind == "def",
            "definitions" => kind == "def" && id == self.symbol,
            "references" => kind != "def" && id == self.symbol,
            "callers" => kind == "call" && id == self.symbol,
            "callees" => kind == "call" && self.caller == self.symbol,
            _ => false,
        };
        if hit {
            let context = if kind == "call" {
                format!("{} -> ", self.caller)
            } else {
                String::new()
            };
            self.rows.push(format!(
                "{}:{} {kind} {context}{id}",
                self.file,
                id.span().start().line
            ));
        }
    }
}
impl<'ast> Visit<'ast> for Index<'_> {
    fn visit_item(&mut self, item: &'ast syn::Item) {
        use syn::Item::*;
        match item {
            Struct(x) => self.record(&x.ident, "def"),
            Enum(x) => self.record(&x.ident, "def"),
            Trait(x) => self.record(&x.ident, "def"),
            Mod(x) => self.record(&x.ident, "def"),
            Type(x) => self.record(&x.ident, "def"),
            Const(x) => self.record(&x.ident, "def"),
            Static(x) => self.record(&x.ident, "def"),
            Fn(x) => {
                self.record(&x.sig.ident, "def");
                let prev = std::mem::replace(&mut self.caller, x.sig.ident.to_string());
                visit::visit_item(self, item);
                self.caller = prev;
                return;
            }
            _ => {}
        }
        visit::visit_item(self, item);
    }
    fn visit_impl_item_fn(&mut self, f: &'ast syn::ImplItemFn) {
        self.record(&f.sig.ident, "def");
        let prev = std::mem::replace(&mut self.caller, f.sig.ident.to_string());
        visit::visit_impl_item_fn(self, f);
        self.caller = prev;
    }
    fn visit_trait_item_fn(&mut self, f: &'ast syn::TraitItemFn) {
        self.record(&f.sig.ident, "def");
        let prev = std::mem::replace(&mut self.caller, f.sig.ident.to_string());
        visit::visit_trait_item_fn(self, f);
        self.caller = prev;
    }
    fn visit_expr_call(&mut self, c: &'ast syn::ExprCall) {
        if self.action != "references"
            && let syn::Expr::Path(p) = c.func.as_ref()
            && let Some(seg) = p.path.segments.last()
        {
            self.record(&seg.ident, "call");
        }
        visit::visit_expr_call(self, c);
    }
    fn visit_expr_method_call(&mut self, c: &'ast syn::ExprMethodCall) {
        self.record(&c.method, "call");
        visit::visit_expr_method_call(self, c);
    }
    fn visit_path_segment(&mut self, s: &'ast syn::PathSegment) {
        self.record(&s.ident, "ref");
        visit::visit_path_segment(self, s);
    }
}

fn scan(ctx: &ToolContext, input: &Value) -> anyhow::Result<String> {
    let action = input["action"].as_str().unwrap_or("map");
    let symbol = input["symbol"].as_str().unwrap_or("");
    anyhow::ensure!(
        action == "map"
            || (!symbol.is_empty()
                && matches!(action, "definitions" | "references" | "callers" | "callees")),
        "specify a valid action and symbol"
    );
    let base = ctx.resolve_read(input["path"].as_str().unwrap_or("."))?;
    let mut index = Index {
        action,
        symbol,
        file: String::new(),
        caller: String::new(),
        rows: vec![],
    };
    let mut bytes = 0;
    let mut skipped = 0;
    let mut truncated = false;
    for entry in ignore::WalkBuilder::new(base)
        .sort_by_file_path(|a, b| a.cmp(b))
        .build()
        .flatten()
    {
        if index.rows.len() >= 150 || bytes >= 8 * 1024 * 1024 {
            truncated = true;
            break;
        }
        let path = entry.path();
        if !entry.file_type().is_some_and(|t| t.is_file())
            || path.extension().is_none_or(|e| e != "rs")
        {
            continue;
        }
        if path.metadata()?.len() > 1024 * 1024 {
            skipped += 1;
            continue;
        }
        let Ok(source) = std::fs::read_to_string(path) else {
            skipped += 1;
            continue;
        };
        bytes += source.len();
        let Ok(ast) = syn::parse_file(&source) else {
            skipped += 1;
            continue;
        };
        index.file = ctx.display(path);
        index.visit_file(&ast);
    }
    Ok(format!(
        "skipped={skipped} truncated={}\n{}",
        truncated || index.rows.len() >= 150,
        index.rows.join("\n")
    ))
}

#[test]
fn finds_rust_call_edges() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("lib.rs"),
        "fn run(){ build(); x.build(); } fn build(){}",
    )
    .unwrap();
    let ctx = ToolContext::new(dir.path());
    for (action, symbol, count) in [
        ("callers", "build", 2),
        ("callees", "run", 2),
        ("definitions", "build", 1),
        ("references", "build", 2),
        ("map", "", 2),
    ] {
        let out = scan(&ctx, &json!({"action":action,"symbol":symbol})).unwrap();
        assert_eq!(out.lines().count(), count + 1, "{out}");
    }

    // Follows ctx.resolve_read: allowed outside root by default, rejected when confined.
    let other_ws = tempfile::tempdir().unwrap();
    let other_ctx = ToolContext::new(other_ws.path());
    assert!(scan(&other_ctx, &json!({"action":"definitions","symbol":"build","path":dir.path()})).is_ok());
    let confined = other_ctx.with_confined_reads(true);
    assert!(scan(&confined, &json!({"action":"definitions","symbol":"build","path":dir.path()})).is_err());
}
