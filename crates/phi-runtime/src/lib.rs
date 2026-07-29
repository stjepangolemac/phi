use std::{
    collections::{HashMap, HashSet},
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
};

use anyhow::{Context, Result, bail};
use include_dir::{Dir, DirEntry, include_dir};
use phi_js::{ExecutionEvent, HostEvent, HostNotification, PluginHost, Registry};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod observability;

pub use observability::Observability;
pub use phi_core::session::SessionInfo;
pub use phi_protocol::{CommandInvocation, CommandSpec, ModelSpec, PickerOptionSpec};

const MAX_EXECUTE_OUTPUT_BYTES: usize = 64 * 1024;

#[derive(Clone)]
pub struct RunOptions {
    pub workspace: PathBuf,
    pub config_path: PathBuf,
    pub session_id: Option<String>,
    pub output_schema: Option<Value>,
    pub observability: Option<Observability>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RuntimeEvent {
    Session {
        id: String,
    },
    History {
        messages: Vec<Value>,
    },
    UserMessage {
        content: String,
    },
    QueuedMessagesInjected {
        contents: Vec<String>,
    },
    ContextUpdated {
        estimated_tokens: u64,
        token_budget: u64,
        compactions: u64,
        input_tokens: Option<u64>,
        cached_tokens: Option<u64>,
        cache_write_tokens: Option<u64>,
        output_tokens: Option<u64>,
    },
    CatalogUpdated {
        catalog: CommandCatalog,
    },
    ActivityChanged {
        activity: String,
    },
    ModelDelta {
        content: String,
    },
    CommentaryDelta {
        content: String,
    },
    CommentaryStarted,
    ReasoningSummaryDelta {
        content: String,
    },
    ToolStarted {
        call_id: String,
        name: String,
        arguments: Value,
    },
    ToolOutput {
        call_id: String,
        name: String,
        content: String,
    },
    ToolCompleted {
        call_id: String,
        name: String,
        result: Value,
    },
    CapabilityStarted {
        execution_id: String,
        call_id: String,
        name: String,
        label: String,
    },
    CapabilityCompleted {
        execution_id: String,
        call_id: String,
        name: String,
        duration_ms: u64,
        error: Option<String>,
    },
    BackgroundStarted {
        job_id: String,
        command: String,
    },
    BackgroundCompleted {
        job_id: String,
        command: String,
        success: bool,
        exit_code: i64,
    },
    Finished {
        content: String,
    },
    Error {
        message: String,
    },
}

pub struct Handle {
    pub events: mpsc::UnboundedReceiver<RuntimeEvent>,
    steering: mpsc::UnboundedSender<Vec<String>>,
    cancellation: CancellationToken,
}

#[derive(Debug, Clone, Serialize)]
pub struct CommandCatalog {
    pub commands: Vec<CommandSpec>,
    pub models: Vec<ModelSpec>,
    pub selected_model: Option<String>,
    pub selected_reasoning: Option<String>,
    pub selected_service_tier: Option<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct HarnessStatus {
    pub version: String,
    pub workspace: String,
    pub home: String,
    pub model: Option<String>,
    pub reasoning: Option<String>,
    pub service_tier: Option<String>,
    pub config: ConfigStatus,
    pub plugin_host: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct ConfigStatus {
    pub path: String,
}

#[derive(Debug)]
pub struct CommandExecution {
    pub session_id: String,
    pub content: String,
    pub role: String,
    pub catalog: CommandCatalog,
    pub action: CommandAction,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandAction {
    Display,
    NewSession,
}

impl Handle {
    pub fn cancel(&self) {
        self.cancellation.cancel();
    }

    pub fn queue_messages(&self, messages: Vec<String>) {
        let _ = self.steering.send(messages);
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionState {
    #[serde(default)]
    messages: Vec<Value>,
    model: String,
    reasoning: String,
    service_tier: String,
    #[serde(default)]
    compactions: u64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Preferences {
    model: String,
    reasoning: String,
    service_tier: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProviderResult {
    #[serde(default)]
    output: String,
    #[serde(default)]
    turn_complete: bool,
    #[serde(default)]
    tool_calls: Vec<ProviderToolCall>,
    #[serde(default)]
    messages: Vec<Value>,
    usage: Option<Value>,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProviderToolCall {
    call_id: String,
    name: String,
    arguments: String,
}

const PREVIOUS_DEFAULT_CONFIG: &str = r#"import openai from "phi:openai";
import files from "phi:files";
import search from "phi:search";
import patch from "phi:patch";
import process from "phi:process";

export default {
  model: "gpt-5.6-luna",
  reasoning: "low",
  serviceTier: "default",
  plugins: [openai(), files(), search(), patch(), process()],
};
"#;

const DEFAULT_CONFIG: &str = r#"import openai from "phi:openai";
import files from "phi:files";
import search from "phi:search";
import patch from "phi:patch";
import process from "phi:process";
import skills from "phi:skills";

export default {
  model: "gpt-5.6-luna",
  reasoning: "low",
  serviceTier: "default",
  plugins: [openai(), files(), search(), patch(), process(), skills()],
};
"#;

static BUNDLED_PLUGINS: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/../../plugins");
const HOST_JS: &str = include_str!("../../../js/host.js");

pub fn initialize_home() -> Result<phi_core::home::PhiHome> {
    let home = phi_core::home::PhiHome::discover()?;
    initialize_at(&home)?;
    Ok(home)
}

pub fn initialize_at(home: &phi_core::home::PhiHome) -> Result<()> {
    fs::create_dir_all(&home.root)?;
    fs::create_dir_all(home.sessions())?;
    let builtins = home.builtins();
    fs::create_dir_all(&builtins)?;
    write_if_changed(&home.plugin_host(), HOST_JS.as_bytes())?;
    for entry in BUNDLED_PLUGINS.entries() {
        materialize_plugin_entry(entry, &builtins.join("plugins"))?;
    }
    let imports = [
        ("phi:openai", builtins.join("plugins/openai/plugin.js")),
        ("phi:files", builtins.join("plugins/files/plugin.js")),
        ("phi:search", builtins.join("plugins/search/plugin.js")),
        ("phi:patch", builtins.join("plugins/patch/plugin.js")),
        ("phi:process", builtins.join("plugins/process/plugin.js")),
        ("phi:skills", builtins.join("plugins/skills/plugin.js")),
    ]
    .into_iter()
    .map(|(name, path)| {
        let url = format!("file://{}", path.display());
        (name, url)
    })
    .collect::<HashMap<_, _>>();
    write_if_changed(
        &home.import_map(),
        serde_json::to_string_pretty(&json!({ "imports": imports }))?.as_bytes(),
    )?;
    match fs::read_to_string(home.config()) {
        Ok(config) if config == PREVIOUS_DEFAULT_CONFIG => {
            write_if_changed(&home.config(), DEFAULT_CONFIG.as_bytes())?;
        }
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            write_if_changed(&home.config(), DEFAULT_CONFIG.as_bytes())?;
        }
        Err(error) => return Err(error).context("read Phi config for migration"),
    }
    Ok(())
}

fn materialize_plugin_entry(entry: &DirEntry<'_>, root: &Path) -> Result<()> {
    match entry {
        DirEntry::Dir(directory) => {
            for entry in directory.entries() {
                materialize_plugin_entry(entry, root)?;
            }
        }
        DirEntry::File(file)
            if file.path().extension().and_then(|value| value.to_str()) == Some("js") =>
        {
            let target = root.join(file.path());
            write_if_changed(&target, file.contents())?;
        }
        DirEntry::File(_) => {}
    }
    Ok(())
}

fn write_if_changed(path: &Path, content: &[u8]) -> Result<()> {
    if fs::read(path).ok().as_deref() == Some(content) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    phi_core::write_atomic(path, content, phi_core::AtomicWriteMode::Overwrite)
}

#[derive(Clone)]
struct HostSlot {
    config: PathBuf,
    cwd: PathBuf,
    host: Arc<PluginHost>,
    restarts: u8,
}

fn host_slot() -> &'static Mutex<Option<HostSlot>> {
    static HOST: OnceLock<Mutex<Option<HostSlot>>> = OnceLock::new();
    HOST.get_or_init(|| Mutex::new(None))
}

async fn plugin_host(options: &RunOptions) -> Result<(Arc<PluginHost>, Registry)> {
    let home = home_for_config(&options.config_path)?;
    let mut slot = host_slot().lock().await;
    if let Some(existing) = slot.as_ref()
        && existing.config == options.config_path
        && existing.cwd == options.workspace
        && !existing.host.has_exited().await?
    {
        let host = Arc::clone(&existing.host);
        drop(slot);
        let registry = serde_json::from_value(
            host.request("reload", json!({}), &CancellationToken::new())
                .await?,
        )?;
        return Ok((host, registry));
    }
    let restarts = slot.as_ref().map_or(0, |existing| existing.restarts + 1);
    if restarts > 1 {
        bail!("plugin host exited twice; restart Phi before retrying");
    }
    let host = PluginHost::start(
        &home.plugin_host(),
        &options.config_path,
        &options.workspace,
        &home.root,
        &home.import_map(),
        &home.deno_lock(),
    )
    .await?;
    *slot = Some(HostSlot {
        config: options.config_path.clone(),
        cwd: options.workspace.clone(),
        host: Arc::clone(&host),
        restarts,
    });
    let registry = host.registry().clone();
    Ok((host, registry))
}

fn home_for_config(config: &Path) -> Result<phi_core::home::PhiHome> {
    let discovered = phi_core::home::PhiHome::discover()?;
    if config == discovered.config() {
        return Ok(discovered);
    }
    Ok(discovered)
}

pub fn command_catalog(options: &RunOptions) -> Result<CommandCatalog> {
    let state = options
        .session_id
        .as_deref()
        .and_then(|id| load_session_state(options, id).ok());
    let preferences = if state.is_none() {
        load_preferences(&home_for_config(&options.config_path)?)
    } else {
        None
    };
    Ok(CommandCatalog {
        commands: commands(),
        models: builtin_models(),
        selected_model: state
            .as_ref()
            .map(|state| state.model.clone())
            .or_else(|| preferences.as_ref().map(|value| value.model.clone()))
            .or_else(|| Some("gpt-5.6-luna".into())),
        selected_reasoning: state
            .as_ref()
            .map(|state| state.reasoning.clone())
            .or_else(|| preferences.as_ref().map(|value| value.reasoning.clone()))
            .or_else(|| Some("low".into())),
        selected_service_tier: state
            .as_ref()
            .map(|state| state.service_tier.clone())
            .or_else(|| preferences.as_ref().map(|value| value.service_tier.clone()))
            .or_else(|| Some("default".into())),
    })
}

pub fn harness_status(options: &RunOptions) -> Result<HarnessStatus> {
    let home = home_for_config(&options.config_path)?;
    let catalog = command_catalog(options)?;
    Ok(HarnessStatus {
        version: env!("CARGO_PKG_VERSION").into(),
        workspace: options.workspace.display().to_string(),
        home: home.root.display().to_string(),
        model: catalog.selected_model,
        reasoning: catalog.selected_reasoning,
        service_tier: catalog.selected_service_tier,
        config: ConfigStatus {
            path: options.config_path.display().to_string(),
        },
        plugin_host: home.plugin_host().display().to_string(),
    })
}

pub fn check_config(home: &phi_core::home::PhiHome, config: &Path, cwd: &Path) -> Result<()> {
    initialize_at(home)?;
    let output = std::process::Command::new("deno")
        .args([
            "run",
            "-A",
            "--quiet",
            &format!("--import-map={}", home.import_map().display()),
            &format!("--lock={}", home.deno_lock().display()),
        ])
        .arg(home.plugin_host())
        .arg(config)
        .arg(cwd)
        .arg(&home.root)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::inherit())
        .spawn()
        .context("deno is required; install it with `brew install deno`")?;
    let mut child = output;
    child
        .stdin
        .as_mut()
        .context("config checker stdin unavailable")?
        .write_all(
            br#"{"type":"request","version":1,"id":"check","method":"initialize","params":{"protocolVersion":1}}
"#,
        )?;
    let output = child.wait_with_output()?;
    if !output.status.success() {
        bail!("config host exited with {}", output.status);
    }
    let line = String::from_utf8(output.stdout)?;
    let response: Value = serde_json::from_str(line.trim())?;
    if let Some(message) = response["message"].as_str() {
        bail!("{message}");
    }
    if response["type"] != "response" {
        bail!("config host returned an invalid handshake");
    }
    Ok(())
}

pub fn execute_command(
    options: &RunOptions,
    invocation: &CommandInvocation,
) -> Result<CommandExecution> {
    let home = home_for_config(&options.config_path)?;
    let (session, mut state) = resolve_session(options)?;
    let mut action = CommandAction::Display;
    let content = match invocation.name.as_str() {
        "new" if invocation.arguments.is_empty() => {
            let session = phi_core::session::Session::create(
                &home.sessions(),
                &phi_core::session::SessionMetadata {
                    workspace: Some(options.workspace.clone()),
                    ..Default::default()
                },
            )?;
            state.messages.clear();
            session.save_state(&serde_json::to_string(&state)?)?;
            action = CommandAction::NewSession;
            return Ok(CommandExecution {
                session_id: session.id().into(),
                content: "New session.".into(),
                role: "note".into(),
                catalog: command_catalog(&RunOptions {
                    session_id: Some(session.id().into()),
                    ..options.clone()
                })?,
                action,
            });
        }
        "model" => {
            let (model, reasoning, service_tier) = model_arguments(invocation)?;
            state.model = model.into();
            if let Some(reasoning) = reasoning {
                state.reasoning = reasoning.into();
            }
            if let Some(service_tier) = service_tier {
                state.service_tier = service_tier.into();
            }
            format!(
                "Model: {} · reasoning: {} · service tier: {}",
                state.model, state.reasoning, state.service_tier
            )
        }
        "reasoning" => {
            let value = exactly_one_argument(invocation, "/reasoning LEVEL")?;
            state.reasoning = value.into();
            format!("Reasoning: {value}")
        }
        "service-tier" => {
            let value = exactly_one_argument(invocation, "/service-tier TIER")?;
            state.service_tier = value.into();
            format!("Service tier: {value}")
        }
        "reload" if invocation.arguments.is_empty() => {
            "Configuration will be reloaded before the next turn.".into()
        }
        _ => bail!("unknown command or invalid arguments: /{}", invocation.name),
    };
    session.save_state(&serde_json::to_string(&state)?)?;
    save_preferences(&home, &state)?;
    let catalog = command_catalog(&RunOptions {
        session_id: Some(session.id().into()),
        ..options.clone()
    })?;
    Ok(CommandExecution {
        session_id: session.id().into(),
        content,
        role: "note".into(),
        catalog,
        action,
    })
}

fn exactly_one_argument<'a>(invocation: &'a CommandInvocation, usage: &str) -> Result<&'a str> {
    let mut arguments = invocation.arguments.split_whitespace();
    let Some(value) = arguments.next() else {
        bail!("usage: {usage}");
    };
    if arguments.next().is_some() {
        bail!("usage: {usage}");
    }
    Ok(value)
}

fn model_arguments(invocation: &CommandInvocation) -> Result<(&str, Option<&str>, Option<&str>)> {
    let mut arguments = invocation.arguments.split_whitespace();
    let Some(model) = arguments.next() else {
        bail!("usage: /model MODEL [REASONING] [SERVICE_TIER]");
    };
    let reasoning = arguments.next();
    let service_tier = arguments.next();
    if arguments.next().is_some() {
        bail!("usage: /model MODEL [REASONING] [SERVICE_TIER]");
    }
    Ok((model, reasoning, service_tier))
}

pub fn plugin_update_notice(_options: &RunOptions) -> Option<String> {
    None
}

pub fn session_history(options: &RunOptions, id: &str) -> Result<Vec<Value>> {
    Ok(load_session_state(options, id)?.messages)
}

pub fn start(options: RunOptions, prompt: String) -> Handle {
    start_messages(options, vec![prompt])
}

pub fn start_messages(options: RunOptions, messages: Vec<String>) -> Handle {
    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel();
    let (frontend_tx, event_rx) = mpsc::unbounded_channel();
    let (steering_tx, steering_rx) = mpsc::unbounded_channel();
    let cancellation = CancellationToken::new();
    let run_cancellation = cancellation.clone();
    let observer = options.observability.clone();
    runtime_worker()
        .send(Box::new(move |local| {
            let run_events = internal_tx.clone();
            let task = local.spawn_local(async move {
                run(
                    options,
                    messages,
                    &run_events,
                    steering_rx,
                    &run_cancellation,
                )
                .await
            });
            local.spawn_local(async move {
                if let Some(message) = runtime_task_error(task.await) {
                    let _ = internal_tx.send(RuntimeEvent::Error { message });
                }
            });
            local.spawn_local(async move {
                while let Some(event) = internal_rx.recv().await {
                    if let Some(observer) = &observer {
                        observer.runtime_event(&event);
                    }
                    if frontend_tx.send(event).is_err() {
                        break;
                    }
                }
            });
        }))
        .expect("runtime worker stopped");
    Handle {
        events: event_rx,
        steering: steering_tx,
        cancellation,
    }
}

type RuntimeTask = Box<dyn FnOnce(&tokio::task::LocalSet) + Send>;

fn runtime_worker() -> &'static mpsc::UnboundedSender<RuntimeTask> {
    static WORKER: OnceLock<mpsc::UnboundedSender<RuntimeTask>> = OnceLock::new();
    WORKER.get_or_init(|| {
        let (tx, mut rx) = mpsc::unbounded_channel::<RuntimeTask>();
        std::thread::Builder::new()
            .name("phi-runtime".into())
            .spawn(move || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("build Phi runtime");
                let local = tokio::task::LocalSet::new();
                local.block_on(&runtime, async {
                    while let Some(task) = rx.recv().await {
                        task(&local);
                    }
                });
            })
            .expect("start Phi runtime");
        tx
    })
}

fn runtime_task_error(
    result: std::result::Result<Result<()>, tokio::task::JoinError>,
) -> Option<String> {
    match result {
        Ok(Ok(())) => None,
        Ok(Err(error)) => Some(format!("{error:#}")),
        Err(error) if error.is_panic() => Some(format!("runtime task panicked: {error}")),
        Err(error) => Some(format!("runtime task stopped: {error}")),
    }
}

async fn run(
    options: RunOptions,
    initial_messages: Vec<String>,
    events: &mpsc::UnboundedSender<RuntimeEvent>,
    mut steering: mpsc::UnboundedReceiver<Vec<String>>,
    cancellation: &CancellationToken,
) -> Result<()> {
    let home = home_for_config(&options.config_path)?;
    initialize_at(&home)?;
    let (host, mut registry) = plugin_host(&options).await?;
    let mut host_notifications = host.subscribe_notifications();
    let mut background_jobs = HashSet::new();
    let mut background_messages = Vec::new();
    if let Some(name) = registry
        .capabilities
        .iter()
        .map(|capability| capability.name.as_str())
        .find(|name| matches!(*name, "phi.session" | "agent.run"))
    {
        bail!("plugin capability collides with core capability: {name}");
    }
    registry.capabilities.push(phi_js::CapabilitySpec {
        name: "phi.session".into(),
        signature: "phi.session()".into(),
        description: "Inspect the active durable session and model selection.".into(),
        returns: "{ id, cwd, model, reasoning, serviceTier }.".into(),
        errors: "Does not fail during an active execute call.".into(),
    });
    registry.capabilities.push(phi_js::CapabilitySpec {
        name: "agent.run".into(),
        signature: "agent(prompt, { label?, output? })".into(),
        description:
            "Run an isolated subagent with the current model; subagents cannot spawn subagents."
                .into(),
        returns: "A string, or parsed JSON when output is supplied.".into(),
        errors: "Fails on provider, cancellation, schema, or output errors.".into(),
    });
    let (session, mut state) = resolve_session_with_registry(&options, &registry)?;
    if let Some(observer) = &options.observability {
        observer.bind_session(session.id(), session.dir());
        observer.record("runtime.started", "info", json!({}));
    }
    send(
        events,
        RuntimeEvent::Session {
            id: session.id().into(),
        },
    )?;
    if options.session_id.is_some() {
        send(
            events,
            RuntimeEvent::History {
                messages: state.messages.clone(),
            },
        )?;
    }
    send(
        events,
        RuntimeEvent::CatalogUpdated {
            catalog: catalog_from_registry(&registry, &state),
        },
    )?;
    for content in initial_messages {
        append_user_message(&session, &mut state, events, content)?;
    }
    send(
        events,
        RuntimeEvent::ActivityChanged {
            activity: "working".into(),
        },
    )?;
    loop {
        if cancellation.is_cancelled() {
            bail!("cancelled");
        }
        while let Ok(notification) = host_notifications.try_recv() {
            let _ = record_background_notification(
                notification,
                session.id(),
                &mut background_jobs,
                &mut background_messages,
                &session,
                events,
            )?;
        }
        if !background_messages.is_empty() {
            state.messages.append(&mut background_messages);
            session.save_state(&serde_json::to_string(&state)?)?;
        }
        let mut stream = host
            .request_events(
                "provider.generate",
                json!({
                    "sessionId": session.id(),
                    "model": state.model,
                    "reasoning": state.reasoning,
                    "serviceTier": state.service_tier,
                    "instructions": system_prompt(&registry),
                    "messages": state.messages,
                    "outputSchema": options.output_schema,
                }),
                cancellation,
            )
            .await?;
        let provider = loop {
            let item = stream
                .recv()
                .await
                .context("plugin host stopped during provider request")?;
            let item = match item {
                Ok(item) => item,
                Err(_) if cancellation.is_cancelled() => bail!("cancelled"),
                Err(message) => return Err(anyhow::Error::msg(message)),
            };
            match item {
                HostEvent::Event { name, value } => {
                    if let Some(event) = host_runtime_event(&name, value) {
                        session.append(&event)?;
                        send(events, event)?;
                    }
                }
                HostEvent::Result(value) => {
                    break serde_json::from_value::<ProviderResult>(value)
                        .context("provider returned an invalid result")?;
                }
            }
        };
        session.append(&json!({
            "type": "provider_completed",
            "output": provider.output,
            "turn_complete": provider.turn_complete,
            "tool_calls": provider.tool_calls,
            "messages": provider.messages,
            "usage": provider.usage,
        }))?;
        state.compactions += provider
            .messages
            .iter()
            .filter(|message| {
                message["kind"] == "provider_item" && message["item"]["type"] == "compaction"
            })
            .count() as u64;
        emit_usage(events, &registry, &state, provider.usage.as_ref())?;
        state.messages.extend(provider.messages);
        for call in &provider.tool_calls {
            state.messages.push(json!({
                "kind": "tool_call",
                "call_id": call.call_id,
                "name": call.name,
                "arguments": call.arguments,
            }));
        }
        session.save_state(&serde_json::to_string(&state)?)?;
        if provider.tool_calls.is_empty() {
            if !provider.turn_complete {
                continue;
            }
            let queued = drain_steering(&mut steering);
            if !queued.is_empty() {
                send(
                    events,
                    RuntimeEvent::QueuedMessagesInjected {
                        contents: queued.clone(),
                    },
                )?;
                for content in queued {
                    append_user_message(&session, &mut state, events, content)?;
                }
                continue;
            }
            send(
                events,
                RuntimeEvent::ActivityChanged {
                    activity: "ready".into(),
                },
            )?;
            send(
                events,
                RuntimeEvent::Finished {
                    content: provider.output,
                },
            )?;
            if background_jobs.is_empty() {
                return Ok(());
            }

            // Keep this run (and its host notification subscription) alive after
            // the model turn finishes. The TUI deliberately retains the Handle
            // while background jobs exist, so late process notifications must be
            // delivered through the same event channel.
            let mut deferred_steering = Vec::new();
            loop {
                tokio::select! {
                    _ = cancellation.cancelled() => bail!("cancelled"),
                    messages = steering.recv() => {
                        let Some(messages) = messages else {
                            return Ok(());
                        };
                        if messages.is_empty() {
                            continue;
                        }
                        // There is no active model/tool boundary to steer while we
                        // wait for a background job. Keep the messages visibly
                        // queued and inject them with the completion continuation.
                        deferred_steering.extend(messages);
                    }
                    notification = host_notifications.recv() => {
                        let notification = match notification {
                            Ok(notification) => notification,
                            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
                        };
                        let outcome = record_background_notification(
                            notification,
                            session.id(),
                            &mut background_jobs,
                            &mut background_messages,
                            &session,
                            events,
                        )?;
                        if outcome == BackgroundNotificationOutcome::Completed {
                            if !deferred_steering.is_empty() {
                                send(
                                    events,
                                    RuntimeEvent::QueuedMessagesInjected {
                                        contents: deferred_steering.clone(),
                                    },
                                )?;
                                for content in deferred_steering.drain(..) {
                                    append_user_message(&session, &mut state, events, content)?;
                                }
                            }
                            state.messages.append(&mut background_messages);
                            session.save_state(&serde_json::to_string(&state)?)?;
                            send(
                                events,
                                RuntimeEvent::ActivityChanged {
                                    activity: "working".into(),
                                },
                            )?;
                            break;
                        }
                        if !background_messages.is_empty() {
                            state.messages.append(&mut background_messages);
                            session.save_state(&serde_json::to_string(&state)?)?;
                        }
                    }
                }
            }
            continue;
        }
        for call in provider.tool_calls {
            if call.name != "execute" {
                bail!("provider requested unsupported tool: {}", call.name);
            }
            let arguments: Value = serde_json::from_str(&call.arguments)
                .with_context(|| format!("execute {} has invalid arguments", call.call_id))?;
            let code = arguments["code"]
                .as_str()
                .context("execute requires a string code field")?;
            let started = RuntimeEvent::ToolStarted {
                call_id: call.call_id.clone(),
                name: "execute".into(),
                arguments: arguments.clone(),
            };
            session.append(&started)?;
            send(events, started)?;
            let (capability_events_tx, mut capability_events_rx) = mpsc::unbounded_channel();
            let child_host = Arc::clone(&host);
            let child_registry = registry.clone();
            let child_workspace = options.workspace.clone();
            let child_model = state.model.clone();
            let child_reasoning = state.reasoning.clone();
            let child_service_tier = state.service_tier.clone();
            let child_cancellation = cancellation.clone();
            let child_observer = options.observability.clone();
            let parent_session_id = session.id().to_owned();
            let core_handler: phi_js::CoreCapabilityHandler = Arc::new(move |name, arguments| {
                let host = Arc::clone(&child_host);
                let registry = child_registry.clone();
                let workspace = child_workspace.clone();
                let model = child_model.clone();
                let reasoning = child_reasoning.clone();
                let service_tier = child_service_tier.clone();
                let cancellation = child_cancellation.clone();
                let observer = child_observer.clone();
                let parent_session_id = parent_session_id.clone();
                Box::pin(async move {
                    if name != "agent.run" {
                        return Err(agent_error(
                            "recursive_call",
                            "subagents cannot spawn subagents",
                        ));
                    }
                    run_child_agent(
                        host,
                        registry,
                        workspace,
                        model,
                        reasoning,
                        service_tier,
                        arguments,
                        &cancellation,
                        observer,
                        &parent_session_id,
                    )
                    .await
                })
            });
            let mut execution = Box::pin(phi_js::execute_with_dispatcher(
                Arc::clone(&host),
                &registry.capabilities,
                HashMap::from([(
                    "phi.session".into(),
                    json!({
                        "id": session.id(),
                        "cwd": options.workspace,
                        "model": state.model,
                        "reasoning": state.reasoning,
                        "serviceTier": state.service_tier,
                    }),
                )]),
                code,
                cancellation,
                Some(capability_events_tx),
                Some(core_handler),
            ));
            let mut execution_capabilities = Vec::new();
            let execution_result = loop {
                tokio::select! {
                    result = &mut execution => break result,
                    Some(event) = capability_events_rx.recv() => {
                        record_execution_capability(&event, &mut execution_capabilities);
                        record_execution_event(
                            event,
                            &call.call_id,
                            &session,
                            &mut state,
                            events,
                        )?;
                    }
                    notification = host_notifications.recv() => {
                        if let Ok(notification) = notification {
                            let _ = record_background_notification(
                                notification,
                                session.id(),
                                &mut background_jobs,
                                &mut background_messages,
                                &session,
                                events,
                            )?;
                        }
                    }
                }
            };
            while let Ok(event) = capability_events_rx.try_recv() {
                record_execution_capability(&event, &mut execution_capabilities);
                record_execution_event(event, &call.call_id, &session, &mut state, events)?;
            }
            let result = match execution_result {
                Ok(value) => value,
                Err(_) if cancellation.is_cancelled() => bail!("cancelled"),
                Err(error) => json!({ "error": format!("{error:#}") }),
            };
            let (result, text) = limit_execute_output(result, &execution_capabilities)?;
            send(
                events,
                RuntimeEvent::ToolOutput {
                    call_id: call.call_id.clone(),
                    name: "execute".into(),
                    content: text.clone(),
                },
            )?;
            let completed = RuntimeEvent::ToolCompleted {
                call_id: call.call_id.clone(),
                name: "execute".into(),
                result: result.clone(),
            };
            session.append(&completed)?;
            send(events, completed)?;
            state.messages.push(json!({
                "kind": "tool_result",
                "call_id": call.call_id,
                "name": "execute",
                "content": text,
            }));
        }
        let queued = drain_steering(&mut steering);
        if !queued.is_empty() {
            send(
                events,
                RuntimeEvent::QueuedMessagesInjected {
                    contents: queued.clone(),
                },
            )?;
            for content in queued {
                append_user_message(&session, &mut state, events, content)?;
            }
        }
        session.save_state(&serde_json::to_string(&state)?)?;
    }
}

fn append_user_message(
    session: &phi_core::session::Session,
    state: &mut SessionState,
    events: &mpsc::UnboundedSender<RuntimeEvent>,
    content: String,
) -> Result<()> {
    let event = RuntimeEvent::UserMessage {
        content: content.clone(),
    };
    session.append(&event)?;
    send(events, event)?;
    state
        .messages
        .push(json!({ "kind": "message", "role": "user", "content": content }));
    session.save_state(&serde_json::to_string(state)?)
}

fn drain_steering(receiver: &mut mpsc::UnboundedReceiver<Vec<String>>) -> Vec<String> {
    let mut queued = Vec::new();
    while let Ok(messages) = receiver.try_recv() {
        queued.extend(messages);
    }
    queued
}

fn agent_error(code: &str, message: impl std::fmt::Display) -> String {
    format!("[agent.{code}] {message}")
}

#[derive(Debug)]
struct ChildRequest {
    prompt: String,
    label: Option<String>,
    output: Option<Value>,
}

fn parse_child_request(arguments: Value) -> std::result::Result<ChildRequest, String> {
    let object = arguments
        .as_object()
        .ok_or_else(|| agent_error("invalid_schema", "agent arguments must be an object"))?;
    let prompt = object
        .get("prompt")
        .and_then(Value::as_str)
        .filter(|prompt| !prompt.is_empty())
        .ok_or_else(|| agent_error("invalid_schema", "prompt must be a non-empty string"))?
        .to_owned();
    let label = match object.get("label") {
        None | Some(Value::Null) => None,
        Some(Value::String(label)) => Some(label.clone()),
        Some(_) => return Err(agent_error("invalid_schema", "label must be a string")),
    };
    let output = object
        .get("output")
        .filter(|value| !value.is_null())
        .cloned();
    if let Some(schema) = &output {
        validate_schema(schema, "$")?;
    }
    Ok(ChildRequest {
        prompt,
        label,
        output,
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_child_agent(
    host: Arc<PluginHost>,
    mut registry: Registry,
    workspace: PathBuf,
    model: String,
    reasoning: String,
    service_tier: String,
    arguments: Value,
    cancellation: &CancellationToken,
    observer: Option<Observability>,
    parent_session_id: &str,
) -> std::result::Result<Value, String> {
    let request = parse_child_request(arguments)?;
    registry
        .capabilities
        .retain(|capability| capability.name != "agent.run");
    let selected = registry
        .models
        .iter()
        .find(|candidate| candidate.id == model)
        .ok_or_else(|| agent_error("provider_failure", format!("unknown model: {model}")))?;
    if request.output.is_some() && !selected.strict_json_schema_capable {
        return Err(agent_error(
            "unsupported_provider",
            format!("model {model} does not support strict structured output"),
        ));
    }

    let child_id = Uuid::new_v4().to_string();
    if let Some(observer) = &observer {
        observer.record(
            "agent.child_started",
            "info",
            json!({
                "parent_session_id": parent_session_id,
                "child_id": child_id,
                "label": request.label,
            }),
        );
    }
    let result = child_agent_loop(
        Arc::clone(&host),
        &registry,
        &workspace,
        &child_id,
        &model,
        &reasoning,
        &service_tier,
        request.prompt,
        request.output.as_ref(),
        cancellation,
    )
    .await;
    if let Some(observer) = &observer {
        observer.record(
            "agent.child_completed",
            if result.is_ok() { "info" } else { "error" },
            json!({
                "parent_session_id": parent_session_id,
                "child_id": child_id,
                "success": result.is_ok(),
                "error": result.as_ref().err(),
            }),
        );
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn child_agent_loop(
    host: Arc<PluginHost>,
    registry: &Registry,
    workspace: &Path,
    child_id: &str,
    model: &str,
    reasoning: &str,
    service_tier: &str,
    prompt: String,
    output_schema: Option<&Value>,
    cancellation: &CancellationToken,
) -> std::result::Result<Value, String> {
    let mut messages = vec![json!({
        "kind": "message",
        "role": "user",
        "content": prompt,
    })];
    loop {
        if cancellation.is_cancelled() {
            return Err(agent_error("cancelled", "parent call was cancelled"));
        }
        let mut stream = host
            .request_events(
                "provider.generate",
                json!({
                    "sessionId": child_id,
                    "model": model,
                    "reasoning": reasoning,
                    "serviceTier": service_tier,
                    "instructions": system_prompt(registry),
                    "messages": messages,
                    "outputSchema": output_schema,
                }),
                cancellation,
            )
            .await
            .map_err(|error| classify_child_error(error.to_string(), cancellation))?;
        let provider = loop {
            let event = stream.recv().await.ok_or_else(|| {
                agent_error(
                    "incomplete_response",
                    "provider stream ended without a result",
                )
            })?;
            match event {
                Err(message) => return Err(classify_child_error(message, cancellation)),
                Ok(HostEvent::Event { .. }) => {}
                Ok(HostEvent::Result(value)) => {
                    break serde_json::from_value::<ProviderResult>(value).map_err(|error| {
                        agent_error(
                            "incomplete_response",
                            format!("invalid provider result: {error}"),
                        )
                    })?;
                }
            }
        };
        messages.extend(provider.messages);
        for call in &provider.tool_calls {
            messages.push(json!({
                "kind": "tool_call",
                "call_id": call.call_id,
                "name": call.name,
                "arguments": call.arguments,
            }));
        }
        if provider.tool_calls.is_empty() {
            if !provider.turn_complete {
                continue;
            }
            return match output_schema {
                None => Ok(Value::String(provider.output)),
                Some(schema) => {
                    let value: Value = serde_json::from_str(&provider.output).map_err(|error| {
                        agent_error(
                            "invalid_json",
                            format!("structured output is not JSON: {error}"),
                        )
                    })?;
                    validate_instance(schema, &value, "$", "$output")?;
                    Ok(value)
                }
            };
        }
        for call in provider.tool_calls {
            if call.name != "execute" {
                return Err(agent_error(
                    "provider_failure",
                    format!("provider requested unsupported tool: {}", call.name),
                ));
            }
            let arguments: Value = serde_json::from_str(&call.arguments).map_err(|error| {
                agent_error(
                    "provider_failure",
                    format!("invalid execute arguments: {error}"),
                )
            })?;
            let code = arguments["code"].as_str().ok_or_else(|| {
                agent_error("provider_failure", "execute requires a string code field")
            })?;
            let core_values = HashMap::from([(
                "phi.session".into(),
                json!({
                    "id": child_id,
                    "cwd": workspace,
                    "model": model,
                    "reasoning": reasoning,
                    "serviceTier": service_tier,
                }),
            )]);
            let result = execute_child_javascript(
                Arc::clone(&host),
                registry.capabilities.clone(),
                core_values,
                code.to_owned(),
                cancellation.clone(),
            )
            .await;
            let value = match result {
                Ok(value) => value,
                Err(_) if cancellation.is_cancelled() => {
                    return Err(agent_error("cancelled", "parent call was cancelled"));
                }
                Err(error) => json!({ "error": format!("{error:#}") }),
            };
            let (_, text) = limit_execute_output(value, &[])
                .map_err(|error| agent_error("provider_failure", format!("{error:#}")))?;
            messages.push(json!({
                "kind": "tool_result",
                "call_id": call.call_id,
                "name": "execute",
                "content": text,
            }));
        }
    }
}

async fn execute_child_javascript(
    host: Arc<PluginHost>,
    capabilities: Vec<phi_js::CapabilitySpec>,
    core_values: HashMap<String, Value>,
    code: String,
    cancellation: CancellationToken,
) -> Result<Value> {
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        runtime.block_on(phi_js::execute(
            host,
            &capabilities,
            core_values,
            &code,
            &cancellation,
        ))
    })
    .await
    .context("child JavaScript worker stopped")?
}

fn classify_child_error(message: String, cancellation: &CancellationToken) -> String {
    if cancellation.is_cancelled() || message.to_ascii_lowercase().contains("abort") {
        agent_error("cancelled", "parent call was cancelled")
    } else if message.starts_with("[agent.refusal]") {
        message
    } else if message.to_ascii_lowercase().contains("incomplete") {
        agent_error("incomplete_response", message)
    } else {
        agent_error("provider_failure", message)
    }
}

fn validate_schema(schema: &Value, path: &str) -> std::result::Result<(), String> {
    let object = schema
        .as_object()
        .ok_or_else(|| agent_error("invalid_schema", format!("{path} must be a schema object")))?;
    const SUPPORTED: &[&str] = &[
        "type",
        "properties",
        "required",
        "additionalProperties",
        "items",
        "enum",
        "const",
        "anyOf",
        "description",
        "title",
        "$defs",
        "$ref",
    ];
    if let Some(keyword) = object.keys().find(|key| !SUPPORTED.contains(&key.as_str())) {
        return Err(agent_error(
            "invalid_schema",
            format!("{path} uses unsupported keyword {keyword}"),
        ));
    }
    if object.contains_key("$ref") {
        return Err(agent_error(
            "invalid_schema",
            format!("{path} uses unsupported $ref resolution"),
        ));
    }
    if let Some(kind) = object.get("type") {
        let valid = |kind: &str| {
            matches!(
                kind,
                "object" | "array" | "string" | "number" | "integer" | "boolean" | "null"
            )
        };
        match kind {
            Value::String(kind) if valid(kind) => {}
            Value::Array(kinds)
                if !kinds.is_empty()
                    && kinds.iter().all(|kind| kind.as_str().is_some_and(valid)) => {}
            _ => {
                return Err(agent_error(
                    "invalid_schema",
                    format!("{path}.type is invalid"),
                ));
            }
        }
    }
    if let Some(properties) = object.get("properties") {
        let properties = properties.as_object().ok_or_else(|| {
            agent_error(
                "invalid_schema",
                format!("{path}.properties must be an object"),
            )
        })?;
        for (name, property) in properties {
            validate_schema(property, &format!("{path}.properties.{name}"))?;
        }
    }
    if let Some(required) = object.get("required") {
        let valid = required
            .as_array()
            .is_some_and(|items| items.iter().all(Value::is_string));
        if !valid {
            return Err(agent_error(
                "invalid_schema",
                format!("{path}.required must be an array of strings"),
            ));
        }
    }
    if let (Some(properties), Some(required)) = (
        object.get("properties").and_then(Value::as_object),
        object.get("required").and_then(Value::as_array),
    ) {
        let required = required
            .iter()
            .filter_map(Value::as_str)
            .collect::<HashSet<_>>();
        if let Some(name) = properties
            .keys()
            .find(|name| !required.contains(name.as_str()))
        {
            return Err(agent_error(
                "invalid_schema",
                format!("{path}.required must include property {name} for strict output"),
            ));
        }
    }
    if let Some(additional) = object.get("additionalProperties")
        && !additional.is_boolean()
    {
        return Err(agent_error(
            "invalid_schema",
            format!("{path}.additionalProperties must be boolean"),
        ));
    }
    if let Some(items) = object.get("items") {
        validate_schema(items, &format!("{path}.items"))?;
    }
    if let Some(any_of) = object.get("anyOf") {
        let variants = any_of
            .as_array()
            .filter(|items| !items.is_empty())
            .ok_or_else(|| {
                agent_error(
                    "invalid_schema",
                    format!("{path}.anyOf must be a non-empty array"),
                )
            })?;
        for (index, variant) in variants.iter().enumerate() {
            validate_schema(variant, &format!("{path}.anyOf[{index}]"))?;
        }
    }
    if let Some(values) = object.get("enum")
        && values.as_array().is_none_or(Vec::is_empty)
    {
        return Err(agent_error(
            "invalid_schema",
            format!("{path}.enum must be a non-empty array"),
        ));
    }
    if let Some(definitions) = object.get("$defs") {
        let definitions = definitions.as_object().ok_or_else(|| {
            agent_error("invalid_schema", format!("{path}.$defs must be an object"))
        })?;
        for (name, definition) in definitions {
            validate_schema(definition, &format!("{path}.$defs.{name}"))?;
        }
    }
    Ok(())
}

fn validate_instance(
    schema: &Value,
    value: &Value,
    schema_path: &str,
    value_path: &str,
) -> std::result::Result<(), String> {
    let object = schema
        .as_object()
        .expect("schema validated before instance");
    if let Some(expected) = object.get("const")
        && value != expected
    {
        return Err(agent_error(
            "schema_validation_failed",
            format!("{value_path} does not equal {schema_path}.const"),
        ));
    }
    if let Some(values) = object.get("enum").and_then(Value::as_array)
        && !values.contains(value)
    {
        return Err(agent_error(
            "schema_validation_failed",
            format!("{value_path} is not in {schema_path}.enum"),
        ));
    }
    if let Some(variants) = object.get("anyOf").and_then(Value::as_array)
        && variants
            .iter()
            .all(|variant| validate_instance(variant, value, schema_path, value_path).is_err())
    {
        return Err(agent_error(
            "schema_validation_failed",
            format!("{value_path} does not match any {schema_path}.anyOf variant"),
        ));
    }
    if let Some(kinds) = object.get("type") {
        let matches_kind = |kind: &str| match kind {
            "object" => value.is_object(),
            "array" => value.is_array(),
            "string" => value.is_string(),
            "number" => value.is_number(),
            "integer" => value.as_i64().is_some() || value.as_u64().is_some(),
            "boolean" => value.is_boolean(),
            "null" => value.is_null(),
            _ => false,
        };
        let valid = kinds.as_str().is_some_and(matches_kind)
            || kinds
                .as_array()
                .is_some_and(|kinds| kinds.iter().filter_map(Value::as_str).any(matches_kind));
        if !valid {
            return Err(agent_error(
                "schema_validation_failed",
                format!("{value_path} has the wrong type"),
            ));
        }
    }
    if let Some(properties) = object.get("properties").and_then(Value::as_object)
        && let Some(instance) = value.as_object()
    {
        if let Some(required) = object.get("required").and_then(Value::as_array) {
            for name in required.iter().filter_map(Value::as_str) {
                if !instance.contains_key(name) {
                    return Err(agent_error(
                        "schema_validation_failed",
                        format!("{value_path}.{name} is required"),
                    ));
                }
            }
        }
        if object.get("additionalProperties") == Some(&Value::Bool(false))
            && let Some(name) = instance.keys().find(|name| !properties.contains_key(*name))
        {
            return Err(agent_error(
                "schema_validation_failed",
                format!("{value_path}.{name} is not allowed"),
            ));
        }
        for (name, property_schema) in properties {
            if let Some(property) = instance.get(name) {
                validate_instance(
                    property_schema,
                    property,
                    &format!("{schema_path}.properties.{name}"),
                    &format!("{value_path}.{name}"),
                )?;
            }
        }
    }
    if let (Some(items), Some(values)) = (object.get("items"), value.as_array()) {
        for (index, item) in values.iter().enumerate() {
            validate_instance(
                items,
                item,
                &format!("{schema_path}.items"),
                &format!("{value_path}[{index}]"),
            )?;
        }
    }
    Ok(())
}

fn resolve_session(options: &RunOptions) -> Result<(phi_core::session::Session, SessionState)> {
    let registry = Registry {
        protocol_version: phi_js::PROTOCOL_VERSION,
        default_model: "gpt-5.6-luna".into(),
        default_reasoning: "low".into(),
        default_service_tier: "default".into(),
        instructions: Vec::new(),
        capabilities: Vec::new(),
        models: Vec::new(),
    };
    resolve_session_with_registry(options, &registry)
}

fn resolve_session_with_registry(
    options: &RunOptions,
    registry: &Registry,
) -> Result<(phi_core::session::Session, SessionState)> {
    let home = home_for_config(&options.config_path)?;
    if let Some(id) = &options.session_id {
        let session = phi_core::session::Session::open(&home.sessions(), id)?;
        let state = serde_json::from_str(&session.load_state()?)?;
        return Ok((session, state));
    }
    let mut state = SessionState {
        messages: Vec::new(),
        model: registry.default_model.clone(),
        reasoning: registry.default_reasoning.clone(),
        service_tier: registry.default_service_tier.clone(),
        compactions: 0,
    };
    apply_preferences(&home, registry, &mut state);
    let session = phi_core::session::Session::create(
        &home.sessions(),
        &phi_core::session::SessionMetadata {
            workspace: Some(options.workspace.clone()),
            model: Some(state.model.clone()),
            reasoning: Some(state.reasoning.clone()),
            service_tier: Some(state.service_tier.clone()),
        },
    )?;
    session.save_state(&serde_json::to_string(&state)?)?;
    Ok((session, state))
}

fn save_preferences(home: &phi_core::home::PhiHome, state: &SessionState) -> Result<()> {
    let preferences = Preferences {
        model: state.model.clone(),
        reasoning: state.reasoning.clone(),
        service_tier: state.service_tier.clone(),
    };
    write_if_changed(
        &home.preferences(),
        serde_json::to_string_pretty(&preferences)?.as_bytes(),
    )
}

fn apply_preferences(
    home: &phi_core::home::PhiHome,
    registry: &Registry,
    state: &mut SessionState,
) {
    let Some(preferences) = load_preferences(home) else {
        return;
    };
    if registry.models.is_empty() {
        state.model = preferences.model;
        state.reasoning = preferences.reasoning;
        state.service_tier = preferences.service_tier;
        return;
    }
    let Some(model) = registry
        .models
        .iter()
        .find(|model| model.id == preferences.model)
    else {
        return;
    };
    state.model = preferences.model;
    state.reasoning = if model.reasoning.contains(&preferences.reasoning) {
        preferences.reasoning
    } else {
        model.default_reasoning.clone()
    };
    state.service_tier = if model.service_tiers.contains(&preferences.service_tier) {
        preferences.service_tier
    } else {
        model.default_service_tier.clone()
    };
}

fn load_preferences(home: &phi_core::home::PhiHome) -> Option<Preferences> {
    let contents = fs::read_to_string(home.preferences()).ok()?;
    serde_json::from_str(&contents).ok()
}

fn load_session_state(options: &RunOptions, id: &str) -> Result<SessionState> {
    let home = home_for_config(&options.config_path)?;
    let session = phi_core::session::Session::open(&home.sessions(), id)?;
    Ok(serde_json::from_str(&session.load_state()?)?)
}

fn system_prompt(registry: &Registry) -> String {
    let capabilities = registry
        .capabilities
        .iter()
        .map(|capability| {
            format!(
                "- `{}` — {} Returns: {} Errors: {}",
                capability.signature, capability.description, capability.returns, capability.errors
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    let plugin_instructions = if registry.instructions.is_empty() {
        String::new()
    } else {
        format!(
            "\n\nPlugin instructions:\n{}",
            registry.instructions.join("\n\n")
        )
    };
    format!(
        "You are Phi, a code-mode agent. Your only tool is `execute({{code}})`. \
`code` must contain JavaScript statements forming an async function body, never shell syntax. \
Keep working until the user's objective is complete. Send progress as commentary. Emit a final \
answer only when the objective is complete or a concrete blocker requires user input. Do not \
launch another agent harness, including Codex or Phi, through `process.exec` to delegate the task. \
Use the frozen global APIs below for every external action. For example, call \
`await web.search({{query: \"...\"}})` for web search or \
`await process.exec({{command: \"...\"}})` when JavaScript needs to run a shell command. \
Imports and ambient runtime APIs are unavailable. Use Promise.all for independent calls. \
Keep raw intermediate data inside the script and return only compact JSON-compatible results.\n\n\
Available APIs:\n{capabilities}{plugin_instructions}"
    )
}

fn host_runtime_event(name: &str, value: Value) -> Option<RuntimeEvent> {
    match name {
        "model_delta" => Some(RuntimeEvent::ModelDelta {
            content: value.as_str().unwrap_or_default().into(),
        }),
        "commentary_delta" => Some(RuntimeEvent::CommentaryDelta {
            content: value.as_str().unwrap_or_default().into(),
        }),
        "commentary_started" => Some(RuntimeEvent::CommentaryStarted),
        "retry_status" if value["state"] == "working" => Some(RuntimeEvent::ActivityChanged {
            activity: "working".into(),
        }),
        "retry_status" => Some(RuntimeEvent::ActivityChanged {
            activity: format!(
                "reconnecting {}/{} in {}ms",
                value["attempt"].as_u64().unwrap_or_default(),
                value["maximum"].as_u64().unwrap_or_default(),
                value["delayMs"].as_u64().unwrap_or_default(),
            ),
        }),
        "reasoning_delta" => Some(RuntimeEvent::ReasoningSummaryDelta {
            content: value.as_str().unwrap_or_default().into(),
        }),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BackgroundNotificationOutcome {
    Ignored,
    Started,
    Completed,
}

fn record_background_notification(
    notification: HostNotification,
    session_id: &str,
    jobs: &mut HashSet<String>,
    messages: &mut Vec<Value>,
    session: &phi_core::session::Session,
    events: &mpsc::UnboundedSender<RuntimeEvent>,
) -> Result<BackgroundNotificationOutcome> {
    if notification.value["sessionId"].as_str() != Some(session_id) {
        return Ok(BackgroundNotificationOutcome::Ignored);
    }
    let job_id = notification.value["jobId"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    let command = notification.value["command"]
        .as_str()
        .unwrap_or_default()
        .to_owned();
    if job_id.is_empty() {
        return Ok(BackgroundNotificationOutcome::Ignored);
    }
    let outcome = match notification.name.as_str() {
        "process.backgrounded" if jobs.insert(job_id.clone()) => {
            let event = RuntimeEvent::BackgroundStarted { job_id, command };
            session.append(&event)?;
            send(events, event)?;
            BackgroundNotificationOutcome::Started
        }
        "process.completed" if jobs.remove(&job_id) => {
            let success = notification.value["success"].as_bool().unwrap_or(false);
            let exit_code = notification.value["exitCode"].as_i64().unwrap_or(-1);
            let event = RuntimeEvent::BackgroundCompleted {
                job_id: job_id.clone(),
                command: command.clone(),
                success,
                exit_code,
            };
            session.append(&event)?;
            send(events, event)?;
            messages.push(json!({
                "kind": "notification",
                "name": "process.completed",
                "content": format!(
                    "Background command {job_id} completed with exit code {exit_code}. +Call process.poll with its jobId to retrieve its final output. Command: {command}"
                ),
            }));
            BackgroundNotificationOutcome::Completed
        }
        _ => BackgroundNotificationOutcome::Ignored,
    };
    Ok(outcome)
}

fn record_execution_event(
    event: ExecutionEvent,
    execution_id: &str,
    session: &phi_core::session::Session,
    state: &mut SessionState,
    events: &mpsc::UnboundedSender<RuntimeEvent>,
) -> Result<()> {
    match event {
        ExecutionEvent::CapabilityStarted {
            call_id,
            name,
            arguments,
        } => {
            let label = capability_label(&name, &arguments);
            let event = RuntimeEvent::CapabilityStarted {
                execution_id: execution_id.into(),
                call_id: call_id.clone(),
                name: name.clone(),
                label: label.clone(),
            };
            session.append(&event)?;
            send(events, event)?;
            state.messages.push(json!({
                "kind": "capability_call",
                "execution_id": execution_id,
                "call_id": call_id,
                "name": name,
                "label": label,
            }));
            session.save_state(&serde_json::to_string(state)?)?;
        }
        ExecutionEvent::CapabilityCompleted {
            call_id,
            name,
            duration_ms,
            error,
        } => {
            let error = error.map(|value| compact_inline(&value, 240));
            let event = RuntimeEvent::CapabilityCompleted {
                execution_id: execution_id.into(),
                call_id: call_id.clone(),
                name: name.clone(),
                duration_ms,
                error: error.clone(),
            };
            session.append(&event)?;
            send(events, event)?;
            state.messages.push(json!({
                "kind": "capability_result",
                "execution_id": execution_id,
                "call_id": call_id,
                "name": name,
                "duration_ms": duration_ms,
                "error": error,
            }));
            session.save_state(&serde_json::to_string(state)?)?;
        }
    }
    Ok(())
}

fn record_execution_capability(event: &ExecutionEvent, names: &mut Vec<String>) {
    if let ExecutionEvent::CapabilityStarted { name, .. } = event
        && !names.contains(name)
    {
        names.push(name.clone());
    }
}

fn limit_execute_output(result: Value, capabilities: &[String]) -> Result<(Value, String)> {
    let text = serde_json::to_string(&result)?;
    if text.len() <= MAX_EXECUTE_OUTPUT_BYTES {
        return Ok((result, text));
    }
    let actual_bytes = text.len();
    let result = json!({
        "error": {
            "code": "execute_output_too_large",
            "message": format!(
                "execute result is {actual_bytes} bytes; the limit is {MAX_EXECUTE_OUTPUT_BYTES} bytes"
            ),
            "limitBytes": MAX_EXECUTE_OUTPUT_BYTES,
            "actualBytes": actual_bytes,
            "capabilities": capabilities,
            "guidance": "Filter, summarize, paginate, or read a narrower range, then retry."
        }
    });
    let text = serde_json::to_string(&result)?;
    Ok((result, text))
}

fn capability_label(name: &str, arguments: &Value) -> String {
    if let Some(arguments) = arguments.as_object() {
        for key in ["path", "pattern", "query", "command"] {
            if let Some(value) = arguments.get(key).and_then(Value::as_str) {
                let detail = if key == "path" {
                    compact_inline(value, 72)
                } else {
                    compact_inline(&serde_json::to_string(value).unwrap_or_default(), 72)
                };
                return format!("{name} {detail}");
            }
        }
        if arguments.is_empty() {
            return name.into();
        }
    }
    let redacted = redact_display_value(arguments);
    let detail = serde_json::to_string(&redacted).unwrap_or_else(|_| "{}".into());
    format!("{name} {}", compact_inline(&detail, 72))
}

fn redact_display_value(value: &Value) -> Value {
    match value {
        Value::Object(values) => Value::Object(
            values
                .iter()
                .map(|(key, value)| {
                    let normalized = key.to_ascii_lowercase();
                    let sensitive = ["token", "password", "secret", "authorization", "cookie"]
                        .iter()
                        .any(|needle| normalized.contains(needle))
                        || matches!(normalized.as_str(), "api_key" | "apikey");
                    (
                        key.clone(),
                        if sensitive {
                            Value::String("<redacted>".into())
                        } else {
                            redact_display_value(value)
                        },
                    )
                })
                .collect(),
        ),
        Value::Array(values) => {
            Value::Array(values.iter().take(5).map(redact_display_value).collect())
        }
        Value::String(value) => Value::String(compact_inline(value, 120)),
        _ => value.clone(),
    }
}

fn compact_inline(value: &str, max_chars: usize) -> String {
    let normalized = value.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut characters = normalized.chars();
    let compact: String = characters.by_ref().take(max_chars).collect();
    if characters.next().is_some() {
        format!("{compact}…")
    } else {
        compact
    }
}

fn emit_usage(
    events: &mpsc::UnboundedSender<RuntimeEvent>,
    registry: &Registry,
    state: &SessionState,
    usage: Option<&Value>,
) -> Result<()> {
    let input = usage.and_then(|value| value["input_tokens"].as_u64());
    let output = usage.and_then(|value| value["output_tokens"].as_u64());
    let cached = usage.and_then(|value| value["input_tokens_details"]["cached_tokens"].as_u64());
    let window = registry
        .models
        .iter()
        .find(|model| model.id == state.model)
        .map_or(272_000, |model| model.context_window);
    send(
        events,
        RuntimeEvent::ContextUpdated {
            estimated_tokens: input.unwrap_or(0),
            token_budget: window,
            compactions: state.compactions,
            input_tokens: input,
            cached_tokens: cached,
            cache_write_tokens: None,
            output_tokens: output,
        },
    )
}

fn send(events: &mpsc::UnboundedSender<RuntimeEvent>, event: RuntimeEvent) -> Result<()> {
    events.send(event).context("frontend stopped")
}

fn catalog_from_registry(registry: &Registry, state: &SessionState) -> CommandCatalog {
    CommandCatalog {
        commands: commands(),
        models: registry.models.iter().map(protocol_model).collect(),
        selected_model: Some(state.model.clone()),
        selected_reasoning: Some(state.reasoning.clone()),
        selected_service_tier: Some(state.service_tier.clone()),
    }
}

fn protocol_model(model: &phi_js::ModelSpec) -> ModelSpec {
    ModelSpec {
        provider: model.provider.clone(),
        id: model.id.clone(),
        model: model.id.clone(),
        label: model.label.clone(),
        description: model.description.clone(),
        context_window: model.context_window,
        compaction_token_limit: model.context_window,
        strict_json_schema_capable: model.strict_json_schema_capable,
        function_tools: true,
        hosted_tools: Vec::new(),
        reasoning: model
            .reasoning
            .iter()
            .cloned()
            .map(PickerOptionSpec::Simple)
            .collect(),
        default_reasoning: model.default_reasoning.clone(),
        service_tiers: model
            .service_tiers
            .iter()
            .cloned()
            .map(PickerOptionSpec::Simple)
            .collect(),
        default_service_tier: model.default_service_tier.clone(),
    }
}

fn builtin_models() -> Vec<ModelSpec> {
    [
        (
            "gpt-5.6-luna",
            "Cost-sensitive, high-volume workloads.",
            "low",
        ),
        ("gpt-5.6-terra", "Balances intelligence and cost.", "medium"),
        ("gpt-5.6-sol", "Complex reasoning and coding.", "medium"),
    ]
    .into_iter()
    .map(|(id, description, reasoning)| {
        protocol_model(&phi_js::ModelSpec {
            id: id.into(),
            label: id.into(),
            description: description.into(),
            provider: "openai".into(),
            context_window: 272_000,
            default_reasoning: reasoning.into(),
            reasoning: ["low", "medium", "high", "xhigh", "max"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            default_service_tier: "default".into(),
            service_tiers: vec!["default".into(), "fast".into()],
            strict_json_schema_capable: true,
        })
    })
    .collect()
}

fn commands() -> Vec<CommandSpec> {
    [
        ("new", "/new", "Start a new session."),
        (
            "model",
            "/model MODEL [REASONING] [SERVICE_TIER]",
            "Select the model and optional provider settings.",
        ),
        (
            "reasoning",
            "/reasoning LEVEL",
            "Select the reasoning effort.",
        ),
        (
            "service-tier",
            "/service-tier TIER",
            "Select the service tier.",
        ),
        ("reload", "/reload", "Reload config before the next turn."),
    ]
    .into_iter()
    .map(|(name, usage, description)| CommandSpec {
        name: name.into(),
        usage: usage.into(),
        description: description.into(),
        source: "core".into(),
    })
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn child_test_host(cwd: &Path) -> (tempfile::TempDir, Arc<PluginHost>, Registry) {
        let state = tempfile::tempdir().unwrap();
        let config = state.path().join("config.js");
        std::fs::write(
            &config,
            r#"
export default {
  model: "test-model",
  reasoning: "low",
  serviceTier: "default",
  plugins: [{
    name: "test",
    instructions: "Child fixture instructions.",
    capabilities: [{
      name: "fixture.read",
      signature: "fixture.read()",
      description: "Read a fixture.",
      returns: "{ value }.",
      errors: "Never fails.",
      async run() { return { value: "isolated" }; },
    }],
    providers: [{
      name: "test-provider",
      async generate(params, context) {
        const prompt = params.messages.find((message) => message.role === "user")?.content;
        if (prompt === "cancel") {
          await new Promise((resolve, reject) => {
            context.signal.addEventListener("abort", reject, { once: true });
          });
        }
        if (prompt === "structured") {
          return { output: '{"answer":"ok"}', turnComplete: true, messages: [] };
        }
        if (prompt === "inspect-instructions") {
          return {
            output: String(params.instructions.includes("Child fixture instructions.")),
            turnComplete: true,
            messages: [],
          };
        }
        if (prompt === "bad-json") {
          return { output: 'not json', turnComplete: true, messages: [] };
        }
        if (prompt === "wrong-shape") {
          return { output: '{"answer":7}', turnComplete: true, messages: [] };
        }
        if (prompt === "refusal") throw new Error("[agent.refusal] no");
        if (prompt === "incomplete") throw new Error("response incomplete");
        const results = params.messages.filter((message) => message.kind === "tool_result");
        if (results.length === 0) {
          return {
            toolCalls: [{ callId: "first", name: "execute", arguments: JSON.stringify({ code: "return await fixture.read();" }) }],
            messages: [],
          };
        }
        if (results.length === 1) {
          return {
            toolCalls: [{ callId: "second", name: "execute", arguments: JSON.stringify({ code: "return {agentType: typeof agent, fixture: await fixture.read()};" }) }],
            messages: [],
          };
        }
        return { output: results[1].content, turnComplete: true, messages: [] };
      },
    }],
    models: [{
      id: "test-model",
      label: "test-model",
      description: "test",
      provider: "test-provider",
      contextWindow: 10000,
      defaultReasoning: "low",
      reasoning: ["low"],
      defaultServiceTier: "default",
      serviceTiers: ["default"],
      strictJsonSchemaCapable: true,
    }],
  }],
};
"#,
        )
        .unwrap();
        let import_map = state.path().join("import_map.json");
        std::fs::write(&import_map, r#"{"imports":{}}"#).unwrap();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let host = PluginHost::start(
            &root.join("js/host.js"),
            &config,
            cwd,
            state.path(),
            &import_map,
            &state.path().join("deno.lock"),
        )
        .await
        .unwrap();
        let registry = host.registry().clone();
        (state, host, registry)
    }

    async fn run_test_child(
        host: Arc<PluginHost>,
        registry: Registry,
        cwd: &Path,
        prompt: &str,
        output: Option<Value>,
    ) -> std::result::Result<Value, String> {
        let mut arguments = json!({ "prompt": prompt });
        if let Some(output) = output {
            arguments["output"] = output;
        }
        run_child_agent(
            host,
            registry,
            cwd.to_owned(),
            "test-model".into(),
            "low".into(),
            "default".into(),
            arguments,
            &CancellationToken::new(),
            None,
            "parent",
        )
        .await
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_agents_use_tools_across_turns_and_return_strict_json() {
        let cwd = tempfile::tempdir().unwrap();
        let (_state, host, registry) = child_test_host(cwd.path()).await;
        let cancellation = CancellationToken::new();
        let plain = run_child_agent(
            Arc::clone(&host),
            registry.clone(),
            cwd.path().to_owned(),
            "test-model".into(),
            "low".into(),
            "default".into(),
            json!({ "prompt": "tools", "label": "not model input" }),
            &cancellation,
            None,
            "parent",
        )
        .await
        .unwrap();
        let plain: Value = serde_json::from_str(plain.as_str().unwrap()).unwrap();
        assert_eq!(plain["agentType"], "undefined");
        assert_eq!(plain["fixture"]["value"], "isolated");

        let structured = run_child_agent(
            host,
            registry,
            cwd.path().to_owned(),
            "test-model".into(),
            "low".into(),
            "default".into(),
            json!({
                "prompt": "structured",
                "output": {
                    "type": "object",
                    "properties": { "answer": { "type": "string" } },
                    "required": ["answer"],
                    "additionalProperties": false
                }
            }),
            &cancellation,
            None,
            "parent",
        )
        .await
        .unwrap();
        assert_eq!(structured, json!({ "answer": "ok" }));
    }

    #[tokio::test]
    async fn child_agents_inherit_plugin_instructions() {
        let cwd = tempfile::tempdir().unwrap();
        let (_state, host, registry) = child_test_host(cwd.path()).await;
        assert_eq!(registry.instructions, vec!["Child fixture instructions."]);
        let result = run_test_child(
            Arc::clone(&host),
            registry,
            cwd.path(),
            "inspect-instructions",
            None,
        )
        .await
        .unwrap();
        assert_eq!(result, json!("true"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn concurrent_child_agents_can_execute_javascript() {
        let cwd = tempfile::tempdir().unwrap();
        let (_state, host, registry) = child_test_host(cwd.path()).await;
        let left = run_test_child(
            Arc::clone(&host),
            registry.clone(),
            cwd.path(),
            "tools",
            None,
        );
        let right = run_test_child(host, registry, cwd.path(), "tools", None);
        let (left, right) = tokio::join!(left, right);
        assert!(left.is_ok(), "{left:?}");
        assert!(right.is_ok(), "{right:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn parent_cancellation_aborts_a_child_provider_call() {
        let cwd = tempfile::tempdir().unwrap();
        let (_state, host, registry) = child_test_host(cwd.path()).await;
        let cancellation = CancellationToken::new();
        let cancel = cancellation.clone();
        let child = run_child_agent(
            host,
            registry,
            cwd.path().to_owned(),
            "test-model".into(),
            "low".into(),
            "default".into(),
            json!({ "prompt": "cancel" }),
            &cancellation,
            None,
            "parent",
        );
        let cancellation_task = async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(child, cancellation_task);
        assert!(result.unwrap_err().starts_with("[agent.cancelled]"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_agent_classifies_structured_provider_failures() {
        let cwd = tempfile::tempdir().unwrap();
        let (_state, host, registry) = child_test_host(cwd.path()).await;
        let schema = json!({
            "type": "object",
            "properties": { "answer": { "type": "string" } },
            "required": ["answer"],
            "additionalProperties": false
        });
        for (prompt, code) in [
            ("bad-json", "invalid_json"),
            ("wrong-shape", "schema_validation_failed"),
            ("refusal", "refusal"),
            ("incomplete", "incomplete_response"),
        ] {
            let error = run_test_child(
                Arc::clone(&host),
                registry.clone(),
                cwd.path(),
                prompt,
                Some(schema.clone()),
            )
            .await
            .unwrap_err();
            assert!(error.starts_with(&format!("[agent.{code}]")), "{error}");
        }

        let mut unsupported = registry.clone();
        unsupported.models[0].strict_json_schema_capable = false;
        let error = run_test_child(
            Arc::clone(&host),
            unsupported,
            cwd.path(),
            "structured",
            Some(schema.clone()),
        )
        .await
        .unwrap_err();
        assert!(error.starts_with("[agent.unsupported_provider]"));

        let left = run_test_child(
            Arc::clone(&host),
            registry.clone(),
            cwd.path(),
            "structured",
            Some(schema.clone()),
        );
        let right = run_test_child(host, registry, cwd.path(), "structured", Some(schema));
        let (left, right) = tokio::join!(left, right);
        assert_eq!(left.unwrap(), json!({ "answer": "ok" }));
        assert_eq!(right.unwrap(), json!({ "answer": "ok" }));
    }

    #[test]
    fn model_command_accepts_picker_arguments() {
        let invocation = CommandInvocation::parse("/model gpt-5.6-sol high fast").expect("command");
        assert_eq!(
            model_arguments(&invocation).expect("valid model arguments"),
            ("gpt-5.6-sol", Some("high"), Some("fast"))
        );

        let invocation = CommandInvocation::parse("/model gpt-5.6-sol").expect("command");
        assert_eq!(
            model_arguments(&invocation).expect("valid model argument"),
            ("gpt-5.6-sol", None, None)
        );
    }

    #[test]
    fn model_command_rejects_missing_or_extra_arguments() {
        for command in ["/model", "/model one two three four"] {
            let invocation = CommandInvocation::parse(command).expect("command");
            assert!(model_arguments(&invocation).is_err());
        }
    }

    #[test]
    fn generated_api_documentation_is_complete_and_compact() {
        let registry = Registry {
            protocol_version: phi_js::PROTOCOL_VERSION,
            default_model: "model".into(),
            default_reasoning: "low".into(),
            default_service_tier: "default".into(),
            instructions: vec!["Use the test instructions.".into()],
            capabilities: vec![phi_js::CapabilitySpec {
                name: "example.lookup".into(),
                signature: "example.lookup({ id })".into(),
                description: "Look up one record.".into(),
                returns: "{ id, value }.".into(),
                errors: "Fails when absent.".into(),
            }],
            models: Vec::new(),
        };
        let prompt = system_prompt(&registry);
        for expected in [
            "example.lookup({ id })",
            "Look up one record.",
            "{ id, value }.",
            "Fails when absent.",
            "Promise.all",
            "JSON-compatible",
            "never shell syntax",
            "process.exec",
            "Keep working until",
            "progress as commentary",
            "Do not launch another agent harness",
            "Use the test instructions.",
        ] {
            assert!(prompt.contains(expected), "missing {expected}");
        }
    }

    #[test]
    fn initialization_enables_skills_without_overwriting_custom_configs() {
        let fresh = tempfile::tempdir().unwrap();
        let fresh_home = phi_core::home::PhiHome {
            root: fresh.path().to_owned(),
        };
        initialize_at(&fresh_home).unwrap();
        assert_eq!(
            fs::read_to_string(fresh_home.config()).unwrap(),
            DEFAULT_CONFIG
        );
        let imports: Value =
            serde_json::from_str(&fs::read_to_string(fresh_home.import_map()).unwrap()).unwrap();
        assert!(
            imports["imports"]["phi:skills"]
                .as_str()
                .unwrap()
                .ends_with("/plugins/skills/plugin.js")
        );

        let previous = tempfile::tempdir().unwrap();
        let previous_home = phi_core::home::PhiHome {
            root: previous.path().to_owned(),
        };
        fs::create_dir_all(&previous_home.root).unwrap();
        fs::write(previous_home.config(), PREVIOUS_DEFAULT_CONFIG).unwrap();
        initialize_at(&previous_home).unwrap();
        assert_eq!(
            fs::read_to_string(previous_home.config()).unwrap(),
            DEFAULT_CONFIG
        );

        let customized = tempfile::tempdir().unwrap();
        let customized_home = phi_core::home::PhiHome {
            root: customized.path().to_owned(),
        };
        fs::create_dir_all(&customized_home.root).unwrap();
        let custom = "export default { plugins: [] };\n";
        fs::write(customized_home.config(), custom).unwrap();
        initialize_at(&customized_home).unwrap();
        assert_eq!(
            fs::read_to_string(customized_home.config()).unwrap(),
            custom
        );
    }

    #[test]
    fn openai_plugin_opts_into_server_managed_compaction() {
        let source = include_str!("../../../plugins/openai/plugin.js");
        assert!(source.contains("contextManagement: [{ type: \"compaction\" }]"));
        assert_eq!(source.matches("context_management:").count(), 2);
        assert!(source.contains("capabilities: [\"web.search\"]"));
        assert!(!source.contains("compaction_token_limit"));
    }

    #[test]
    fn provider_tool_surface_is_execute_only() {
        let source = include_str!("../../../plugins/openai/plugin.js");
        assert!(source.contains("tools: [executeTool()]"));
        assert!(source.contains("The code must be JavaScript, never shell syntax"));
        assert!(source.contains("await process.exec"));
        assert!(!source.contains("emit?.(\"tool_started\""));
        assert!(!source.contains("emit?.(\"tool_completed\""));
        assert!(host_runtime_event("tool_started", json!({})).is_none());
        assert!(host_runtime_event("tool_completed", json!({})).is_none());
    }

    #[test]
    fn retry_status_maps_to_provider_neutral_activity() {
        let event = host_runtime_event(
            "retry_status",
            json!({
                "state": "waiting",
                "attempt": 2,
                "maximum": 4,
                "delayMs": 400,
            }),
        )
        .expect("retry activity");
        match event {
            RuntimeEvent::ActivityChanged { activity } => {
                assert_eq!(activity, "reconnecting 2/4 in 400ms");
            }
            _ => panic!("unexpected retry event"),
        }
    }

    #[test]
    fn execute_output_limit_returns_a_small_structured_error() {
        let capabilities = vec!["search.files".into(), "phi.session".into()];
        let (result, text) =
            limit_execute_output(json!("x".repeat(MAX_EXECUTE_OUTPUT_BYTES)), &capabilities)
                .unwrap();
        assert_eq!(result["error"]["code"], "execute_output_too_large");
        assert_eq!(result["error"]["limitBytes"], MAX_EXECUTE_OUTPUT_BYTES);
        assert!(result["error"]["actualBytes"].as_u64().unwrap() > MAX_EXECUTE_OUTPUT_BYTES as u64);
        assert_eq!(result["error"]["capabilities"], json!(capabilities));
        assert!(text.len() < MAX_EXECUTE_OUTPUT_BYTES);
        assert!(!text.contains(&"x".repeat(1_000)));
    }

    #[test]
    fn execute_output_limit_preserves_results_within_the_limit() {
        let expected = json!({ "value": "small" });
        let (result, text) = limit_execute_output(expected.clone(), &[]).unwrap();
        assert_eq!(result, expected);
        assert_eq!(text, serde_json::to_string(&expected).unwrap());
    }

    #[test]
    fn agent_contract_validates_arguments_and_supported_schemas() {
        let request = parse_child_request(json!({
            "prompt": "Return a record",
            "label": "local trace only",
            "output": {
                "type": "object",
                "properties": { "name": { "type": "string" } },
                "required": ["name"],
                "additionalProperties": false
            }
        }))
        .unwrap();
        assert_eq!(request.prompt, "Return a record");
        assert_eq!(request.label.as_deref(), Some("local trace only"));
        let schema = request.output.unwrap();
        validate_instance(&schema, &json!({ "name": "Phi" }), "$", "$output").unwrap();
        let error = validate_instance(
            &schema,
            &json!({ "name": 7, "extra": true }),
            "$",
            "$output",
        )
        .unwrap_err();
        assert!(error.starts_with("[agent.schema_validation_failed]"));

        for arguments in [
            json!({}),
            json!({ "prompt": "" }),
            json!({ "prompt": "ok", "label": 3 }),
            json!({ "prompt": "ok", "output": { "type": "mystery" } }),
            json!({ "prompt": "ok", "output": { "pattern": "x" } }),
        ] {
            assert!(parse_child_request(arguments).is_err());
        }
    }

    #[test]
    fn agent_error_categories_are_stable() {
        for code in [
            "provider_failure",
            "cancelled",
            "refusal",
            "invalid_schema",
            "invalid_json",
            "schema_validation_failed",
            "incomplete_response",
            "unsupported_provider",
            "recursive_call",
        ] {
            assert_eq!(
                agent_error(code, "detail"),
                format!("[agent.{code}] detail")
            );
        }
    }

    #[test]
    fn capability_labels_are_compact_and_redact_sensitive_fields() {
        assert_eq!(
            capability_label("files.read", &json!({ "path": "README.md" })),
            "files.read README.md"
        );
        assert_eq!(
            capability_label("search.text", &json!({ "pattern": "PluginHost" })),
            "search.text \"PluginHost\""
        );
        let label = capability_label(
            "service.call",
            &json!({
                "token": "private",
                "nested": { "password": "private" },
                "value": "x".repeat(200),
            }),
        );
        assert!(!label.contains("private"));
        assert!(label.contains("<redacted>"));
        assert!(label.chars().count() < 100);
    }

    #[test]
    fn background_notifications_classify_completion_for_runtime_wakeup() {
        let root = tempfile::tempdir().unwrap();
        let session = phi_core::session::Session::create(
            root.path(),
            &phi_core::session::SessionMetadata::default(),
        )
        .unwrap();
        let (events, mut received) = mpsc::unbounded_channel();
        let mut jobs = HashSet::new();
        let mut messages = Vec::new();
        let value = |completed| {
            let mut value = json!({
                "sessionId": session.id(),
                "jobId": "job-test",
                "command": "sleep 1"
            });
            if completed {
                value["success"] = json!(true);
                value["exitCode"] = json!(0);
            }
            value
        };

        let started = record_background_notification(
            HostNotification {
                name: "process.backgrounded".into(),
                value: value(false),
            },
            session.id(),
            &mut jobs,
            &mut messages,
            &session,
            &events,
        )
        .unwrap();
        assert_eq!(started, BackgroundNotificationOutcome::Started);
        assert!(matches!(
            received.try_recv().unwrap(),
            RuntimeEvent::BackgroundStarted { .. }
        ));

        let completed = record_background_notification(
            HostNotification {
                name: "process.completed".into(),
                value: value(true),
            },
            session.id(),
            &mut jobs,
            &mut messages,
            &session,
            &events,
        )
        .unwrap();
        assert_eq!(completed, BackgroundNotificationOutcome::Completed);
        assert!(jobs.is_empty());
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0]["kind"], "notification");
        assert!(matches!(
            received.try_recv().unwrap(),
            RuntimeEvent::BackgroundCompleted { .. }
        ));
    }

    #[test]
    fn preferences_persist_valid_model_settings_and_reject_stale_values() {
        let root = tempfile::tempdir().unwrap();
        let home = phi_core::home::PhiHome {
            root: root.path().to_owned(),
        };
        let registry = Registry {
            protocol_version: phi_js::PROTOCOL_VERSION,
            default_model: "default".into(),
            default_reasoning: "low".into(),
            default_service_tier: "default".into(),
            instructions: Vec::new(),
            capabilities: Vec::new(),
            models: vec![phi_js::ModelSpec {
                id: "selected".into(),
                label: "selected".into(),
                description: "test".into(),
                provider: "test".into(),
                context_window: 1,
                default_reasoning: "medium".into(),
                reasoning: vec!["medium".into(), "high".into()],
                default_service_tier: "default".into(),
                service_tiers: vec!["default".into(), "fast".into()],
                strict_json_schema_capable: false,
            }],
        };
        let selected = SessionState {
            messages: Vec::new(),
            model: "selected".into(),
            reasoning: "high".into(),
            service_tier: "fast".into(),
            compactions: 0,
        };
        save_preferences(&home, &selected).unwrap();

        let mut restored = SessionState {
            messages: Vec::new(),
            model: "default".into(),
            reasoning: "low".into(),
            service_tier: "default".into(),
            compactions: 0,
        };
        apply_preferences(&home, &registry, &mut restored);
        assert_eq!(restored.model, "selected");
        assert_eq!(restored.reasoning, "high");
        assert_eq!(restored.service_tier, "fast");

        std::fs::write(
            home.preferences(),
            r#"{"model":"selected","reasoning":"gone","serviceTier":"gone"}"#,
        )
        .unwrap();
        apply_preferences(&home, &registry, &mut restored);
        assert_eq!(restored.model, "selected");
        assert_eq!(restored.reasoning, "medium");
        assert_eq!(restored.service_tier, "default");

        std::fs::write(
            home.preferences(),
            r#"{"model":"gone","reasoning":"high","serviceTier":"fast"}"#,
        )
        .unwrap();
        restored.model = "default".into();
        restored.reasoning = "low".into();
        restored.service_tier = "default".into();
        apply_preferences(&home, &registry, &mut restored);
        assert_eq!(restored.model, "default");
        assert_eq!(restored.reasoning, "low");
        assert_eq!(restored.service_tier, "default");
    }

    #[test]
    fn runtime_panics_become_visible_errors() {
        let local = tokio::task::LocalSet::new();
        local.block_on(
            &tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap(),
            async {
                let task = tokio::task::spawn_local(async {
                    panic!("test panic");
                    #[allow(unreachable_code)]
                    Ok(())
                });
                let message = runtime_task_error(task.await).unwrap();
                assert!(message.starts_with("runtime task panicked:"));
                assert!(message.contains("test panic"));
            },
        );
    }
}
