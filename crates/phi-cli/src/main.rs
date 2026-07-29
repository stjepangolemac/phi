use std::{collections::HashSet, io::Write, path::PathBuf};

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(name = "phi", version)]
struct Cli {
    /// Starting directory for relative plugin paths and processes.
    #[arg(long)]
    cwd: Option<PathBuf>,
    /// JavaScript configuration path. Defaults to $PHI_HOME/config.js.
    #[arg(long)]
    config: Option<PathBuf>,
    #[arg(long)]
    json: bool,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    Init,
    Doctor,
    Status,
    Run {
        prompt: String,
    },
    Resume {
        session: Option<String>,
        prompt: Option<String>,
    },
    /// Serve one-shot agent requests over line-framed JSON-RPC on stdin/stdout.
    Rpc {
        #[arg(long)]
        session: Option<String>,
    },
    CheckConfig,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    tokio::task::LocalSet::new().run_until(run()).await
}

async fn run() -> Result<()> {
    let cli = Cli::parse();
    let observability = phi_runtime::Observability::from_env()?;
    let cwd = cli
        .cwd
        .unwrap_or(std::env::current_dir()?)
        .canonicalize()
        .context("starting directory does not exist")?;
    let home = phi_runtime::initialize_home()?;
    let config_path = cli.config.unwrap_or_else(|| home.config());
    if !config_path.is_file() {
        bail!("config not found: {}", config_path.display());
    }
    let options = || phi_runtime::RunOptions {
        workspace: cwd.clone(),
        config_path: config_path.clone(),
        session_id: None,
        output_schema: None,
        observability: observability.clone(),
    };
    match cli.command {
        None => phi_tui::launch(options(), None).await,
        Some(Command::Init) => {
            println!("initialized {}", home.root.display());
            Ok(())
        }
        Some(Command::Doctor) => {
            phi_runtime::check_config(&home, &config_path, &cwd)?;
            println!("home: {}", home.root.display());
            println!("config: {}", config_path.display());
            println!("deno: {}", deno_version()?);
            println!("ok");
            Ok(())
        }
        Some(Command::Status) => {
            let status = phi_runtime::harness_status(&options())?;
            if cli.json {
                print_json(&status)
            } else {
                print_status(&status);
                Ok(())
            }
        }
        Some(Command::Run { prompt }) => run_frontend(options(), prompt, cli.json).await,
        Some(Command::Resume { session, prompt }) => match (session, prompt) {
            (None, None) => {
                let sessions = phi_core::session::list(&home.sessions())?;
                phi_tui::launch_resume_picker(options(), sessions).await
            }
            (Some(session), Some(prompt)) => {
                let mut options = options();
                options.session_id = Some(session);
                run_frontend(options, prompt, cli.json).await
            }
            _ => bail!("usage: phi resume [SESSION_ID \"prompt\"]"),
        },
        Some(Command::Rpc { session }) => {
            let mut options = options();
            options.session_id = session;
            run_rpc(options).await
        }
        Some(Command::CheckConfig) => {
            phi_runtime::check_config(&home, &config_path, &cwd)?;
            println!("config ok");
            Ok(())
        }
    }
}

fn deno_version() -> Result<String> {
    let output = std::process::Command::new("deno")
        .arg("--version")
        .output()
        .context("deno is required; install it with `brew install deno`")?;
    if !output.status.success() {
        bail!("deno --version failed");
    }
    Ok(String::from_utf8(output.stdout)?
        .lines()
        .next()
        .unwrap_or("deno")
        .into())
}

async fn run_rpc(mut options: phi_runtime::RunOptions) -> Result<()> {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    let request: serde_json::Value = match serde_json::from_str(line.trim()) {
        Ok(request) => request,
        Err(error) => {
            return rpc_error(
                serde_json::Value::Null,
                -32700,
                &format!("parse error: {error}"),
            );
        }
    };
    let id = request
        .get("id")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    if request.get("jsonrpc").and_then(|value| value.as_str()) != Some("2.0") {
        return rpc_error(id, -32600, "invalid JSON-RPC request");
    }
    if request.get("method").and_then(|value| value.as_str()) != Some("agent.run") {
        return rpc_error(id, -32601, "method not found");
    }
    let Some(params) = request.get("params").and_then(|value| value.as_object()) else {
        return rpc_error(id, -32602, "agent.run requires object params");
    };
    let Some(prompt) = params.get("prompt").and_then(|value| value.as_str()) else {
        return rpc_error(id, -32602, "agent.run requires a string prompt");
    };
    options.output_schema = params
        .get("schema")
        .filter(|value| !value.is_null())
        .cloned();
    let structured = options.output_schema.is_some();
    let mut handle = phi_runtime::start(options, prompt.into());
    let mut session_id = None;
    let mut background_jobs = HashSet::new();
    while let Some(event) = handle.events.recv().await {
        match &event {
            phi_runtime::RuntimeEvent::Session { id } => session_id = Some(id.clone()),
            phi_runtime::RuntimeEvent::BackgroundStarted { job_id, .. } => {
                background_jobs.insert(job_id.clone());
                emit_json(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "agent.event",
                    "params": event
                }))?;
            }
            phi_runtime::RuntimeEvent::BackgroundCompleted { job_id, .. } => {
                background_jobs.remove(job_id);
                emit_json(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "method": "agent.event",
                    "params": event
                }))?;
            }
            phi_runtime::RuntimeEvent::Finished { content } if background_jobs.is_empty() => {
                let value = if structured {
                    match serde_json::from_str(content) {
                        Ok(value) => value,
                        Err(error) => {
                            return rpc_error(
                                id,
                                -32001,
                                &format!("agent returned invalid structured output: {error}"),
                            );
                        }
                    }
                } else {
                    serde_json::Value::String(content.clone())
                };
                return emit_json(&serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": { "value": value, "sessionId": session_id }
                }));
            }
            phi_runtime::RuntimeEvent::Error { message } => {
                return rpc_error(id, -32000, message);
            }
            _ => emit_json(&serde_json::json!({
                "jsonrpc": "2.0",
                "method": "agent.event",
                "params": event
            }))?,
        }
    }
    rpc_error(id, -32000, "agent stopped without a result")
}

fn rpc_error(id: serde_json::Value, code: i64, message: &str) -> Result<()> {
    emit_json(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message }
    }))
}

async fn run_frontend(
    options: phi_runtime::RunOptions,
    prompt: String,
    json_output: bool,
) -> Result<()> {
    let mut handle = phi_runtime::start(options, prompt);
    let mut streamed = false;
    let mut background_jobs = HashSet::new();
    while let Some(event) = handle.events.recv().await {
        match &event {
            phi_runtime::RuntimeEvent::BackgroundStarted { job_id, .. } => {
                background_jobs.insert(job_id.clone());
            }
            phi_runtime::RuntimeEvent::BackgroundCompleted { job_id, .. } => {
                background_jobs.remove(job_id);
            }
            _ => {}
        }
        if json_output {
            emit_json(&event)?;
            match event {
                phi_runtime::RuntimeEvent::Finished { .. } if background_jobs.is_empty() => {
                    return Ok(());
                }
                phi_runtime::RuntimeEvent::Error { message } => bail!(message),
                _ => continue,
            }
        }
        match event {
            phi_runtime::RuntimeEvent::Session { id } => eprintln!("session: {id}"),
            phi_runtime::RuntimeEvent::ModelDelta { content } => {
                streamed = true;
                print!("{content}");
                std::io::stdout().flush()?;
            }
            phi_runtime::RuntimeEvent::ToolOutput { content, .. } => {
                println!("\n{content}");
            }
            phi_runtime::RuntimeEvent::ToolStarted { name, .. } => {
                eprintln!("running tool: {name}")
            }
            phi_runtime::RuntimeEvent::ToolCompleted { name, .. } => {
                eprintln!("tool complete: {name}")
            }
            phi_runtime::RuntimeEvent::Finished { content } => {
                if streamed {
                    println!()
                } else {
                    println!("{content}")
                }
                if background_jobs.is_empty() {
                    return Ok(());
                }
                streamed = false;
            }
            phi_runtime::RuntimeEvent::Error { message } => bail!(message),
            _ => {}
        }
    }
    bail!("runtime stopped without finishing")
}

fn print_status(status: &phi_runtime::HarnessStatus) {
    println!("version: {}", status.version);
    println!("cwd: {}", status.workspace);
    println!("home: {}", status.home);
    println!(
        "model: {} · {} · {}",
        status.model.as_deref().unwrap_or("none"),
        status.reasoning.as_deref().unwrap_or("none"),
        status.service_tier.as_deref().unwrap_or("none")
    );
    println!("config: {}", status.config.path);
    println!("plugin host: {}", status.plugin_host);
}

fn print_json(value: &impl serde::Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn emit_json(value: &impl serde::Serialize) -> Result<()> {
    serde_json::to_writer(std::io::stdout().lock(), value)?;
    println!();
    std::io::stdout().flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resume_accepts_interactive_and_explicit_forms() {
        let interactive = Cli::try_parse_from(["phi", "resume"]).unwrap();
        assert!(matches!(
            interactive.command,
            Some(Command::Resume {
                session: None,
                prompt: None
            })
        ));

        let explicit = Cli::try_parse_from([
            "phi",
            "resume",
            "00000000-0000-4000-8000-000000000000",
            "Continue",
        ])
        .unwrap();
        assert!(matches!(
            explicit.command,
            Some(Command::Resume {
                session: Some(session),
                prompt: Some(prompt)
            }) if session == "00000000-0000-4000-8000-000000000000" && prompt == "Continue"
        ));
    }
}
