//! Unified command-line entry point for Myriad.

use std::io::Write;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use myriad_core::agent::{Agent, AgentEvent};
use myriad_core::config::Config;
use myriad_core::orchestrator::{Guardrails, Orchestrator};
use myriad_core::prompt::SystemPrompt;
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
  /plan <goal>           Enter Plan mode (read-only) and investigate the goal.
  /execute               Approve the plan and switch to Execute mode.
  /mode                  Show the current mode and guardrail counters.
  /clear                 Reset the conversation (old branches stay on disk).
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

fn render_event(event: AgentEvent) {
    match event {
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
    }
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

    // Three-layer system prompt: base, profile, project rules, dynamic context.
    let mut system_prompt = SystemPrompt::new();
    if let Some(profile) = &config.agent.profile {
        let profile_dirs = vec![
            cwd.join("profiles"),
            config_path
                .parent()
                .map(|dir| dir.join("profiles"))
                .unwrap_or_default(),
        ];
        match myriad_core::prompt::load_profile_from(&profile_dirs, profile) {
            Ok(instructions) => system_prompt = system_prompt.role(profile.clone(), instructions),
            Err(error) => eprintln!("warning: {error}"),
        }
    }
    if let Ok(rules) = std::fs::read_to_string(cwd.join("AGENTS.md")) {
        system_prompt = system_prompt.project_rules(rules);
    }
    system_prompt = system_prompt.dynamic(format!("Workspace: {}", cwd.display()));

    let mut options = myriad_core::agent::AgentOptions::new(&model);
    options.system = system_prompt.render();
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
    let agent = Agent::new(provider, tools, ctx, options).with_session(session);
    let mut orchestrator = Orchestrator::new(agent, Guardrails::default());

    println!(
        "myriad {} \u{2014} provider: {provider_name}, model: {model}, workspace: {}",
        env!("CARGO_PKG_VERSION"),
        cwd.display()
    );
    println!("session: {}", session_path.display());
    println!("Type /help for commands, /exit to quit.");

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    loop {
        print!("\n[{}] \u{276f} ", orchestrator.mode());
        std::io::stdout().flush()?;
        let Some(line) = lines.next_line().await? else {
            break;
        };
        let input = line.trim();
        if input.is_empty() {
            continue;
        }
        if let Some(goal) = input.strip_prefix("/plan ") {
            match orchestrator.plan(goal.trim(), render_event).await {
                Ok(outcome) => {
                    println!();
                    eprintln!("[plan] stop: {:?}", outcome.stop_reason);
                }
                Err(error) => eprintln!("\nerror: {error}"),
            }
            continue;
        }
        match input {
            "/exit" | "/quit" => break,
            "/execute" => {
                orchestrator.approve_plan();
                println!("execute mode approved (step budget reset)");
                continue;
            }
            "/mode" => {
                println!(
                    "mode: {}, execute steps: {}/{}, consecutive failures: {}/{}, session nodes: {}",
                    orchestrator.mode(),
                    orchestrator.steps(),
                    orchestrator.guardrails().max_steps,
                    orchestrator.consecutive_failures(),
                    orchestrator.guardrails().max_consecutive_failures,
                    orchestrator.agent().session().len(),
                );
                continue;
            }
            "/clear" => {
                orchestrator.agent_mut().clear_history()?;
                println!("history cleared (new root, old branches kept on disk)");
                continue;
            }
            "/help" => {
                print!("{USAGE}");
                continue;
            }
            _ => {}
        }

        match orchestrator.turn(input, render_event).await {
            Ok(outcome) => {
                println!();
                eprintln!(
                    "[turn] mode: {}, stop: {:?}, tokens: {} in / {} out",
                    orchestrator.mode(),
                    outcome.stop_reason,
                    outcome.usage.input_tokens,
                    outcome.usage.output_tokens
                );
            }
            Err(error) => eprintln!("\nerror: {error}"),
        }
    }
    Ok(())
}
