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
  myriad                         Start the interactive REPL.
  myriad models [--json]         Fetch live model catalog from the configured provider.
                [--provider P]

Commands inside the REPL:
  /plan <goal>           Enter Plan mode (read-only) and investigate the goal.
  /execute               Approve the plan and switch to Execute mode.
  /mode                  Show the current mode and guardrail counters.
  /models                Fetch and list models from the active provider.
  /model <id>            Hot-swap model (auto-routes protocol & endpoint via catalog).
  /clear                 Reset the conversation (old branches stay on disk).
  /help                  Show this help.
  /exit, /quit           Leave the REPL.

The daemon binary is `myriadd`.
";

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("myriad {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Some("--help" | "-h") => {
            print!("{USAGE}");
            return Ok(());
        }
        Some("tui") => {
            let client = myriad_tui::DaemonClient::connect_default().ok();
            myriad_tui::run(myriad_tui::App::new(), client)?;
            return Ok(());
        }
        Some("models") => {
            return cmd_models(&args[1..]).await;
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

async fn cmd_models(args: &[String]) -> anyhow::Result<()> {
    let mut as_json = false;
    let mut provider_override: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => as_json = true,
            "--provider" | "-p" => {
                i += 1;
                let name = args
                    .get(i)
                    .ok_or_else(|| anyhow::anyhow!("`--provider` requires a provider name"))?;
                provider_override = Some(name.clone());
            }
            other => anyhow::bail!("unknown option for `models`: `{other}`"),
        }
        i += 1;
    }

    let config = Config::load_default()?;
    let (name, provider_config) = match provider_override.as_deref() {
        Some(name) => {
            let entry = config
                .providers
                .get(name)
                .ok_or_else(|| anyhow::anyhow!("provider `{name}` is not configured"))?;
            (name, entry)
        }
        None => config.selected_provider()?,
    };
    let resilience = config.limits.resilience();
    let models = provider_config.fetch_models(&resilience).await?;

    if as_json {
        println!("{}", serde_json::to_string_pretty(&models)?);
    } else {
        print_models_table(name, &models);
    }
    Ok(())
}

fn print_models_table(provider_name: &str, models: &[myriad_wire::ModelInfo]) {
    println!(
        "Models for provider `{provider_name}` ({} total):",
        models.len()
    );
    for model in models {
        let api = model.recommended_api.as_deref().unwrap_or("-");
        let ctx = model
            .context_limit
            .map(|n| format!("{}k", n / 1000))
            .unwrap_or_else(|| "-".to_string());
        let effort = if model.reasoning_efforts.is_empty() {
            String::new()
        } else {
            format!("  reasoning=[{}]", model.reasoning_efforts.join(","))
        };
        let endpoint = model
            .recommended_api
            .as_deref()
            .and_then(|proto| model.api_endpoints.get(proto))
            .map(|url| format!("  {url}"))
            .unwrap_or_default();
        println!(
            "  {:<28} api={:<17} ctx={:<7}{effort}{endpoint}",
            model.id, api, ctx
        );
    }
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
    let resilience = config.limits.resilience();
    let provider: Arc<dyn Provider> = Arc::from(provider_config.build_with(resilience.clone())?);
    let model = config
        .agent
        .model
        .clone()
        .unwrap_or_else(|| provider_config.model.clone());

    let cwd = std::env::current_dir().context("cannot determine working directory")?;
    let mut ctx = ToolContext::new(&cwd).with_hooks(config.hooks.hooks());
    if let Some(policy) = config.sandbox.policy(&cwd)? {
        ctx = ctx.with_sandbox(policy);
    }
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

    let mut cached_catalog: Vec<myriad_wire::ModelInfo> = Vec::new();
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
        if let Some(target_model) = input.strip_prefix("/model ") {
            let target_model = target_model.trim();
            if target_model.is_empty() {
                println!("current model: {}", orchestrator.agent().model());
                continue;
            }
            if cached_catalog.is_empty()
                && let Ok(models) = provider_config.fetch_models(&resilience).await
            {
                cached_catalog = models;
            }
            match provider_config.build_for_model(target_model, &cached_catalog, resilience.clone())
            {
                Ok((new_provider, kind, endpoint)) => {
                    orchestrator
                        .agent_mut()
                        .set_provider(Arc::from(new_provider));
                    orchestrator.agent_mut().set_model(target_model);
                    println!(
                        "switched model -> {target_model} (protocol: {kind:?}, endpoint: {endpoint})"
                    );
                }
                Err(error) => eprintln!("error switching model: {error}"),
            }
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
            "/models" => {
                match provider_config.fetch_models(&resilience).await {
                    Ok(models) => {
                        print_models_table(provider_name, &models);
                        cached_catalog = models;
                    }
                    Err(error) => eprintln!("error fetching models: {error}"),
                }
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
