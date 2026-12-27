//! CLI subcommands for encrypted vault auth, model discovery, and `myriadd`
//! daemon management.

use std::io::Write;

use anyhow::Context;
use myriad_core::config::Config;

pub(crate) fn cmd_daemon(args: &[String]) -> anyhow::Result<()> {
    let cwd = std::env::current_dir().context("cannot determine working directory")?;
    let socket = Config::default_socket_path();
    let log_path = Config::default_log_path();
    let sub = args.first().map(String::as_str).unwrap_or("status");

    match sub {
        "status" => match myriad_tui::DaemonClient::connect(&socket).and_then(|mut c| c.health()) {
            Ok(h) => {
                println!(
                    "myriadd online\n  socket:    {}\n  pid:       {}\n  version:   {}\n  mode:      {}\n  workspace: {}\n  sessions:  {}\n  tasks:     {}\n  uptime:    {}s",
                    socket.display(),
                    h.get("pid").and_then(|v| v.as_u64()).unwrap_or(0),
                    h.get("version").and_then(|v| v.as_str()).unwrap_or("-"),
                    h.get("mode")
                        .and_then(|v| v.as_str())
                        .unwrap_or("agent-daemon"),
                    h.get("workspace").and_then(|v| v.as_str()).unwrap_or("-"),
                    h.get("sessions").and_then(|v| v.as_u64()).unwrap_or(0),
                    h.get("swarm_tasks").and_then(|v| v.as_u64()).unwrap_or(0),
                    h.get("uptime_ms").and_then(|v| v.as_u64()).unwrap_or(0) / 1000,
                );
                Ok(())
            }
            Err(_) => {
                println!("myriadd is not running (socket: {})", socket.display());
                Ok(())
            }
        },
        "start" => {
            if let Some(sock) = crate::ensure_daemon_running(&cwd) {
                println!(
                    "myriadd started (socket: {}, log: {})",
                    sock.display(),
                    log_path.display()
                );
                Ok(())
            } else {
                anyhow::bail!("failed to start `myriadd` — check {}", log_path.display());
            }
        }
        "stop" => {
            let Ok(mut client) = myriad_tui::DaemonClient::connect(&socket) else {
                println!("myriadd is not running");
                return Ok(());
            };
            let _ = client.request("daemon.shutdown", serde_json::json!({}));
            for _ in 0..30 {
                if !socket.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            println!("myriadd stopped");
            Ok(())
        }
        "restart" => {
            if let Ok(mut client) = myriad_tui::DaemonClient::connect(&socket) {
                let _ = client.request("daemon.shutdown", serde_json::json!({}));
                for _ in 0..30 {
                    if !socket.exists() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(30));
                }
            }
            if let Some(sock) = crate::ensure_daemon_running(&cwd) {
                println!("myriadd restarted (socket: {})", sock.display());
                Ok(())
            } else {
                anyhow::bail!("failed to restart `myriadd`");
            }
        }
        "logs" => {
            if !log_path.exists() {
                println!("no daemon log yet at {}", log_path.display());
                return Ok(());
            }
            let content = std::fs::read_to_string(&log_path)?;
            let lines: Vec<&str> = content.lines().collect();
            let start = lines.len().saturating_sub(50);
            for line in &lines[start..] {
                println!("{line}");
            }
            Ok(())
        }
        other => anyhow::bail!(
            "unknown daemon command `{other}` (expected status|start|stop|restart|logs)"
        ),
    }
}

pub(crate) fn cmd_auth(args: &[String]) -> anyhow::Result<()> {
    let vault = myriad_core::CredentialVault::open_default();
    match args.first().map(String::as_str) {
        Some("list") | None => {
            let names = vault.list()?;
            if names.is_empty() {
                println!("No credentials stored in encrypted vault.");
            } else {
                println!("Encrypted vault providers:");
                for name in names {
                    println!("  - {name}");
                }
            }
            Ok(())
        }
        Some("set") => {
            let provider = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("usage: myriad auth set <provider> [api_key]"))?;
            let key = match args.get(2) {
                Some(k) => k.clone(),
                None => {
                    print!("Enter API key for `{provider}`: ");
                    std::io::stdout().flush()?;
                    let mut line = String::new();
                    std::io::stdin().read_line(&mut line)?;
                    line.trim().to_string()
                }
            };
            anyhow::ensure!(!key.is_empty(), "API key cannot be empty");
            vault.set(provider, &key)?;
            println!("Saved encrypted key for `{provider}` in local vault.");
            Ok(())
        }
        Some("remove" | "rm") => {
            let provider = args
                .get(1)
                .ok_or_else(|| anyhow::anyhow!("usage: myriad auth remove <provider>"))?;
            if vault.remove(provider)? {
                println!("Removed `{provider}` from encrypted vault.");
            } else {
                println!("No entry found for `{provider}`.");
            }
            Ok(())
        }
        Some(other) => {
            anyhow::bail!("unknown `auth` subcommand `{other}` (expected: set, list, remove)")
        }
    }
}

pub(crate) async fn cmd_models(args: &[String]) -> anyhow::Result<()> {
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

pub(crate) fn print_models_table(provider_name: &str, models: &[myriad_wire::ModelInfo]) {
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
