//! Shared session assembly helpers used by CLI, Web, and Daemon so hooks,
//! sandboxes, approvals, skills, system prompts, MCP servers, and LSP
//! diagnostics never drift across frontends.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use myriad_tools::{LspClient, McpClient, ToolContext, ToolRegistry, register_mcp_tools_prefixed};
use tokio::sync::Mutex;

use crate::config::Config;
use crate::prompt::{SystemPrompt, discover_project_rules, load_profile_from, workspace_context_lines};
use crate::skills::{discover_skills, format_skills_index};

const EXTENSION_TIMEOUT: Duration = Duration::from_secs(5);

/// Build a [`ToolContext`] with configured hooks, OS sandbox, and approval policy.
pub fn build_tool_context(config: &Config, cwd: &Path) -> anyhow::Result<ToolContext> {
    let mut ctx = ToolContext::new(cwd).with_hooks(config.hooks.hooks());
    ctx.watchdog = config.reasoning.watchdog;
    ctx.budget = Arc::new(myriad_tools::budget::Budget::from_spec(
        &config.budget.to_spec(),
    ));
    if let Some(policy) = config.sandbox.policy(cwd)? {
        ctx = ctx.with_sandbox(policy);
    }
    if let Some(approval) = config.approval.policy()? {
        ctx = ctx.with_approval(approval);
    }
    Ok(ctx)
}

/// Assemble the cache-friendly system prompt:
/// static base -> role profile -> skills index -> project rules -> dynamic context.
pub fn render_system_prompt(
    base_prompt: Option<&str>,
    config: &Config,
    cwd: &Path,
    session_workspace: Option<&Path>,
    scratch_dir: Option<&Path>,
) -> String {
    let config_path = Config::default_path();
    let profile_dirs = vec![
        cwd.join("profiles"),
        config_path
            .parent()
            .map(|dir| dir.join("profiles"))
            .unwrap_or_default(),
    ];
    let mut system = SystemPrompt::new();
    if let Some(base) = base_prompt {
        system = system.base(base);
    }
    if let Some(profile) = &config.agent.profile
        && let Ok(instructions) = load_profile_from(&profile_dirs, profile)
    {
        system = system.role(profile.clone(), instructions);
    }
    let skill_root = session_workspace.unwrap_or(cwd);
    if let Some(index) = format_skills_index(&discover_skills(skill_root)) {
        system = system.skills(index);
    }
    if let Some(rules) = discover_project_rules(skill_root) {
        system = system.project_rules(rules);
    }
    for line in workspace_context_lines(cwd, session_workspace, scratch_dir) {
        system = system.dynamic(line);
    }
    system.render()
}

/// Best-effort startup for enabled `[mcp.servers.*]` and `[lsp.servers.*]`
/// entries. Missing binaries or slow handshakes return warning strings instead
/// of failing session startup.
pub async fn attach_configured_extensions(
    registry: &mut ToolRegistry,
    config: &Config,
    workspace: &Path,
) -> Vec<String> {
    let mut warnings = Vec::new();

    for (name, server) in &config.mcp.servers {
        if !server.enabled {
            continue;
        }
        let args: Vec<&str> = server.args.iter().map(String::as_str).collect();
        let outcome = tokio::time::timeout(EXTENSION_TIMEOUT, async {
            let mut client = McpClient::spawn_with_env(&server.command, &args, &server.env).await?;
            client.initialize().await?;
            let client = Arc::new(Mutex::new(client));
            let tools = register_mcp_tools_prefixed(registry, name, client).await?;
            Ok::<_, anyhow::Error>(tools)
        })
        .await;
        match outcome {
            Ok(Ok(_tools)) => {}
            Ok(Err(err)) => warnings.push(format!("MCP server `{name}` unavailable: {err}")),
            Err(_) => warnings.push(format!(
                "MCP server `{name}` timed out after {}s",
                EXTENSION_TIMEOUT.as_secs()
            )),
        }
    }

    for (name, server) in &config.lsp.servers {
        if !server.enabled {
            continue;
        }
        let args: Vec<&str> = server.args.iter().map(String::as_str).collect();
        let outcome = tokio::time::timeout(EXTENSION_TIMEOUT, async {
            let mut client = LspClient::spawn(&server.command, &args).await?;
            client.initialize(workspace).await?;
            Ok::<_, anyhow::Error>(Arc::new(Mutex::new(client)))
        })
        .await;
        match outcome {
            Ok(Ok(client)) => {
                registry.add_lsp_diagnostics(
                    client,
                    server.language_id.clone(),
                    server.extensions.clone(),
                );
            }
            Ok(Err(err)) => warnings.push(format!("LSP server `{name}` unavailable: {err}")),
            Err(_) => warnings.push(format!(
                "LSP server `{name}` timed out after {}s",
                EXTENSION_TIMEOUT.as_secs()
            )),
        }
    }

    warnings
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LspServerConfig, McpServerConfig};

    #[test]
    fn build_tool_context_attaches_approval_policy() {
        let mut cfg = Config::default();
        cfg.approval.mode = Some("block".into());
        let dir = tempfile::tempdir().unwrap();
        let ctx = build_tool_context(&cfg, dir.path()).unwrap();
        assert_eq!(
            ctx.approval().unwrap().mode(),
            myriad_tools::ApprovalMode::Block
        );
    }

    #[test]
    fn render_system_prompt_places_skills_before_dynamic_context() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join(".myriad/skills/demo");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: demo\ndescription: Demo skill\n---\n\nSteps.\n",
        )
        .unwrap();
        let rendered = render_system_prompt(
            Some("Base prompt."),
            &Config::default(),
            dir.path(),
            Some(dir.path()),
            None,
        );
        let skills_pos = rendered.find("## Available skills").unwrap();
        let context_pos = rendered.find("## Context").unwrap();
        assert!(skills_pos < context_pos, "{rendered}");
    }

    #[tokio::test]
    async fn attach_configured_extensions_warns_instead_of_failing() {
        let mut cfg = Config::default();
        cfg.mcp.servers.insert(
            "missing_mcp".into(),
            McpServerConfig {
                command: "definitely-nonexistent-myriad-mcp-bin".into(),
                args: vec![],
                env: Default::default(),
                enabled: true,
            },
        );
        cfg.lsp.servers.insert(
            "missing_lsp".into(),
            LspServerConfig {
                command: "definitely-nonexistent-myriad-lsp-bin".into(),
                args: vec![],
                language_id: "rust".into(),
                extensions: vec![".rs".into()],
                enabled: true,
            },
        );
        let dir = tempfile::tempdir().unwrap();
        let mut registry = ToolRegistry::core();
        let warnings = attach_configured_extensions(&mut registry, &cfg, dir.path()).await;
        assert_eq!(warnings.len(), 2, "{warnings:?}");
    }
}
