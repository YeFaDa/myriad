//! Unified command-line entry point for Myriad.

use std::io::Write;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use myriad_core::agent::{Agent, AgentEvent, AgentOptions};
use myriad_core::config::Config;
use myriad_core::prompt;
use myriad_core::session::SessionTree;
use myriad_tools::{ToolContext, ToolRegistry};
use myriad_wire::Provider;
use tokio::io::{AsyncBufReadExt, BufReader};

const USAGE: &str = "\
myriad - native high-performance Coding & Cyber swarm agent

Usage:
  myriad [--help | --version]
  myriad                 Start the interactive REPL.

Commands inside the REPL:
  /clear                 Reset the conversation history.
  /help                  Show this help.
  /exit, /quit           Leave the REPL.

The daemon binary is `myriadd`.
";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let arg = std::env::args().nth(1);
    match arg.as_deref() {
        Some("--version" | "-V") => {
            println!("myriad {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help" | "-h") => {
            print!("{USAGE}");
            return Ok(());
        }
        Some(other) => {
            eprintln!("myriad: unknown argument `{other}`");
            eprintln!("try `myriad --help`");
            std::process::exit(2);
        }
        None => {}
    }

    repl().await
}

async fn repl() -> anyhow::Result<()> {
    let config = Config::load_default()?;
    let config_path = Config::default_path();
    if config.providers.is_empty() {
        anyhow::bail!(
            "no providers configured.\nCreate `{}` with at least one provider entry, for example:\n\n\
[agent]\nprovider = \"deepseek\"\n\n\
[providers.deepseek]\nkind = \"openai\"\nbase_url = \"https://api.deepseek.com\"\napi_key_env = \"DEEPSEEK_API_KEY\"\nmodel = \"deepseek-chat\"\n",
            config_path.display()
        );
    }

    let (provider_name, provider_config) = config.selected_provider()?;
    let provider: Arc<dyn Provider> =
        Arc::from(provider_config.build_with(config.limits.resilience())?);
    let model = config
        .agent
        .model
        .clone()
        .unwrap_or_else(|| provider_config.model.clone());

    let cwd = std::env::current_dir().context("cannot determine working directory")?;
    let ctx = ToolContext::new(&cwd);
    let tools = ToolRegistry::core();

    let mut options = AgentOptions::new(&model);
    options.system = prompt::CODING_AGENT.to_string();
    options.max_tokens = config.agent.max_tokens;
    options.temperature = config.agent.temperature;
    if let Some(rounds) = config.agent.max_tool_rounds {
        options.max_tool_rounds = rounds;
    }

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    let session_path = cwd
        .join(".myriad/sessions")
        .join(format!("session-{stamp}.jsonl"));
    let session = SessionTree::open(&session_path)?;
    let mut agent = Agent::new(provider, tools, ctx, options).with_session(session);

    println!(
        "myriad {} \u{2014} provider: {provider_name}, model: {model}, workspace: {}",
        env!("CARGO_PKG_VERSION"),
        cwd.display()
    );
    println!("session: {}", session_path.display());
    println!("Type /help for commands, /exit to quit.");

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("\n\u{276f} ");
        std::io::stdout().flush()?;
        let Some(line) = lines.next_line().await? else {
            break;
        };
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        match input {
            "/exit" | "/quit" => break,
            "/clear" => {
                agent.clear_history()?;
                println!("history cleared (new root, old branches kept on disk)");
                continue;
            }
            "/help" => {
                print!("{USAGE}");
                continue;
            }
            _ => {}
        }

        let result = agent
            .run_turn(input, |event| match event {
                AgentEvent::TextDelta(text) => {
                    print!("{text}");
                    let _ = std::io::stdout().flush();
                }
                AgentEvent::ThinkingDelta(text) => {
                    eprint!("\x1b[2m{text}\x1b[0m");
                    let _ = std::io::stderr().flush();
                }
                AgentEvent::ToolCallStarted { name, .. } => {
                    eprintln!("\n[tool] {name} \u{2026}");
                }
                AgentEvent::ToolCallFinished { name, result, .. } => {
                    eprintln!(
                        "[tool] {name} -> {} ({} bytes{})",
                        if result.is_error { "error" } else { "ok" },
                        result.content.len(),
                        if result.is_error { ", see content" } else { "" }
                    );
                }
            })
            .await;

        match result {
            Ok(outcome) => {
                println!();
                eprintln!(
                    "[turn] stop: {:?}, tokens: {} in / {} out",
                    outcome.stop_reason, outcome.usage.input_tokens, outcome.usage.output_tokens
                );
            }
            Err(error) => eprintln!("\nerror: {error:#}"),
        }
    }
    Ok(())
}
