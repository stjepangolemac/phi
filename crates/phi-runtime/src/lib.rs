use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use include_dir::{Dir, DirEntry, include_dir};
use phi_js::{ExecutionEvent, HostEvent, PluginHost, Registry};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

mod observability;

pub use observability::Observability;
pub use phi_core::session::SessionInfo;
pub use phi_protocol::{CommandInvocation, CommandSpec, ModelSpec, PickerOptionSpec};

const MAX_COMPUTE_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_CAPABILITY_OUTPUT_BYTES: usize = 64 * 1024;
const DEFAULT_CAPABILITY_OUTPUT_BYTES: usize = 4096;
const MAX_REQUESTED_CAPABILITY_OUTPUT_BYTES: usize = 60 * 1024;
const MAX_POLL_WAIT_MS: u64 = 30_000;
const MAX_VISIBLE_CAPABILITIES: usize = 64;
// At most six JSON bytes can be needed per input byte (for escaped controls).
// This keeps 64 rendered name/label pairs safely inside the poll envelope.
const MAX_CAPABILITY_METADATA_BYTES: usize = 64;
const POLL_ENVELOPE_RESERVE_BYTES: usize = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ComputeStatus {
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl ComputeStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Copy)]
enum OutputChannel {
    Stdout,
    Stderr,
}

struct OutputChunk {
    channel: OutputChannel,
    data: String,
}

struct CapabilityInvocation {
    id: String,
    name: String,
    label: String,
    started: Instant,
    duration_ms: Option<u64>,
    status: &'static str,
    output: VecDeque<OutputChunk>,
    output_bytes: usize,
    overwritten: bool,
}

struct ComputeJobState {
    status: ComputeStatus,
    duration_ms: Option<u64>,
    result: Option<Value>,
    error: Option<String>,
    capabilities: Vec<CapabilityInvocation>,
}

struct ComputeJob {
    id: String,
    execution_id: String,
    started: Instant,
    cancellation: CancellationToken,
    state: Mutex<ComputeJobState>,
    changed: Notify,
}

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
    /// Adds `job_id` to the run's set of unmatched detached computations.
    ComputeDetached {
        job_id: String,
        execution_id: String,
    },
    /// Removes `job_id` from the run's set of unmatched detached computations.
    ComputeCompleted {
        job_id: String,
    },
    /// Ends one assistant response. This ends the run only when no detached
    /// computation IDs remain unmatched.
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
    _cancellation_guard: HandleCancellationGuard,
}

struct HandleCancellationGuard(CancellationToken);

impl Drop for HandleCancellationGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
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

const LEGACY_DEFAULT_CONFIG: &str = r#"import openai from "phi:openai";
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

const PREVIOUS_DEFAULT_CONFIG: &str = r#"import openai from "phi:openai";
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
  agentProfiles: [
    {
      name: "fast",
      description: "Simple, bounded, primarily mechanical work.",
      model: "gpt-5.6-luna",
      reasoning: "low",
      serviceTier: "default",
    },
    {
      name: "balanced",
      description: "Ordinary investigation and implementation.",
      model: "gpt-5.6-terra",
      reasoning: "medium",
      serviceTier: "default",
    },
    {
      name: "deep",
      description: "Difficult, ambiguous, high-consequence, or adversarial reasoning.",
      model: "gpt-5.6-sol",
      reasoning: "high",
      serviceTier: "default",
    },
  ],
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
        Ok(config)
            if matches!(
                config.as_str(),
                LEGACY_DEFAULT_CONFIG | PREVIOUS_DEFAULT_CONFIG
            ) =>
        {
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
        phi_js::validate_registry(&registry)?;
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
        cancellation: cancellation.clone(),
        _cancellation_guard: HandleCancellationGuard(cancellation),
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
    steering: mpsc::UnboundedReceiver<Vec<String>>,
    cancellation: &CancellationToken,
) -> Result<()> {
    let session_cancellation = cancellation.child_token();
    let jobs = Arc::new(Mutex::new(HashMap::new()));
    let result = run_inner(
        options,
        initial_messages,
        events,
        steering,
        &session_cancellation,
        Arc::clone(&jobs),
    )
    .await;
    finish_session(result, session_cancellation, jobs).await
}

async fn finish_session(
    result: Result<()>,
    session_cancellation: CancellationToken,
    jobs: Arc<Mutex<HashMap<String, Arc<ComputeJob>>>>,
) -> Result<()> {
    session_cancellation.cancel();
    let jobs = jobs.lock().await.values().cloned().collect::<Vec<_>>();
    for job in jobs {
        wait_for_job(&job, None).await;
    }
    result
}

async fn run_inner(
    options: RunOptions,
    initial_messages: Vec<String>,
    events: &mpsc::UnboundedSender<RuntimeEvent>,
    mut steering: mpsc::UnboundedReceiver<Vec<String>>,
    cancellation: &CancellationToken,
    jobs: Arc<Mutex<HashMap<String, Arc<ComputeJob>>>>,
) -> Result<()> {
    let home = home_for_config(&options.config_path)?;
    initialize_at(&home)?;
    let (host, mut registry) = plugin_host(&options).await?;
    let (compute_done_tx, mut compute_done_rx) = mpsc::unbounded_channel::<ComputeCompletion>();
    let mut detached_jobs = HashSet::new();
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
        errors: "Does not fail during an active compute call.".into(),
    });
    let agent_capability = agent_capability(&registry.agent_profiles);
    registry.capabilities.push(agent_capability);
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
        if !detached_jobs.is_empty() {
            arbitrate_detached_inputs(
                DetachedWake::Pending,
                &mut compute_done_rx,
                &mut steering,
                &mut detached_jobs,
                &session,
                &mut state,
                events,
            )?;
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
            if detached_jobs.is_empty() {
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
                return Ok(());
            }
            send(
                events,
                RuntimeEvent::Finished {
                    content: provider.output,
                },
            )?;
            if arbitrate_detached_inputs(
                DetachedWake::Pending,
                &mut compute_done_rx,
                &mut steering,
                &mut detached_jobs,
                &session,
                &mut state,
                events,
            )?
            .resume
            {
                send(
                    events,
                    RuntimeEvent::ActivityChanged {
                        activity: "working".into(),
                    },
                )?;
                continue;
            }
            loop {
                let wake = tokio::select! {
                    _ = cancellation.cancelled() => bail!("cancelled"),
                    completed = compute_done_rx.recv() => DetachedWake::Completion(completed),
                    messages = steering.recv() => DetachedWake::Steering(messages),
                };
                let arbitration = arbitrate_detached_inputs(
                    wake,
                    &mut compute_done_rx,
                    &mut steering,
                    &mut detached_jobs,
                    &session,
                    &mut state,
                    events,
                )?;
                if arbitration.resume {
                    send(
                        events,
                        RuntimeEvent::ActivityChanged {
                            activity: "working".into(),
                        },
                    )?;
                    break;
                }
                if arbitration.channel_closed {
                    return Ok(());
                }
            }
            continue;
        }
        for call in provider.tool_calls {
            let arguments = serde_json::from_str::<Value>(&call.arguments).unwrap_or(Value::Null);
            let started = RuntimeEvent::ToolStarted {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                arguments: arguments.clone(),
            };
            session.append(&started)?;
            send(events, started)?;
            let result = handle_compute_tool(
                &call.name,
                arguments,
                Arc::clone(&host),
                &registry,
                &options,
                &state,
                session.id(),
                &call.call_id,
                cancellation,
                Arc::clone(&jobs),
                compute_done_tx.clone(),
                events.clone(),
            )
            .await;
            if result["status"] == "running"
                && let Some(job_id) = result["jobId"].as_str()
            {
                detached_jobs.insert(job_id.to_owned());
                send(
                    events,
                    RuntimeEvent::ComputeDetached {
                        job_id: job_id.to_owned(),
                        execution_id: call.call_id.clone(),
                    },
                )?;
            }
            let (result, text) = limit_compute_output(result, &[])?;
            send(
                events,
                RuntimeEvent::ToolOutput {
                    call_id: call.call_id.clone(),
                    name: call.name.clone(),
                    content: text.clone(),
                },
            )?;
            let completed = RuntimeEvent::ToolCompleted {
                call_id: call.call_id.clone(),
                name: call.name.clone(),
                result: result.clone(),
            };
            session.append(&completed)?;
            send(events, completed)?;
            state.messages.push(json!({
                "kind": "tool_result",
                "call_id": call.call_id,
                "name": call.name,
                "content": text,
            }));
        }
        let detached_inputs_saved = if detached_jobs.is_empty() {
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
            false
        } else {
            arbitrate_detached_inputs(
                DetachedWake::Pending,
                &mut compute_done_rx,
                &mut steering,
                &mut detached_jobs,
                &session,
                &mut state,
                events,
            )?
            .resume
        };
        if !detached_inputs_saved {
            session.save_state(&serde_json::to_string(&state)?)?;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_compute_tool(
    name: &str,
    arguments: Value,
    host: Arc<PluginHost>,
    registry: &Registry,
    options: &RunOptions,
    state: &SessionState,
    session_id: &str,
    execution_id: &str,
    parent_cancellation: &CancellationToken,
    jobs: Arc<Mutex<HashMap<String, Arc<ComputeJob>>>>,
    completed: mpsc::UnboundedSender<ComputeCompletion>,
    runtime_events: mpsc::UnboundedSender<RuntimeEvent>,
) -> Value {
    let Some(arguments) = arguments.as_object() else {
        return compute_error("invalid_arguments", "arguments must be an object");
    };
    match name {
        "compute" => {
            if !has_only(
                arguments,
                &["code", "path", "input", "detachAfterMs", "inspect"],
            ) {
                return compute_error("invalid_arguments", "compute has unknown options");
            }
            let inspect = match arguments.get("inspect") {
                None => false,
                Some(Value::Bool(value)) => *value,
                Some(_) => return compute_error("invalid_arguments", "inspect must be a boolean"),
            };
            let source =
                match resolve_compute_source(arguments, &options.workspace, parent_cancellation)
                    .await
                {
                    Ok(source) => source,
                    Err(_) if parent_cancellation.is_cancelled() => {
                        return compute_error("cancelled", "computation was cancelled");
                    }
                    Err(message) => return compute_error("invalid_arguments", message),
                };
            let detach_after_ms = match optional_nonnegative(arguments.get("detachAfterMs")) {
                Ok(value) => value,
                Err(message) => return compute_error("invalid_arguments", message),
            };
            let cancellation = parent_cancellation.child_token();
            let job = Arc::new(ComputeJob {
                id: format!("compute-{}", Uuid::new_v4()),
                execution_id: execution_id.to_owned(),
                started: Instant::now(),
                cancellation,
                state: Mutex::new(ComputeJobState {
                    status: ComputeStatus::Running,
                    duration_ms: None,
                    result: None,
                    error: None,
                    capabilities: Vec::new(),
                }),
                changed: Notify::new(),
            });
            jobs.lock().await.insert(job.id.clone(), Arc::clone(&job));
            spawn_compute(
                Arc::clone(&job),
                host,
                registry.clone(),
                options.clone(),
                state.clone(),
                session_id.to_owned(),
                source,
                completed,
                runtime_events,
            );
            match detach_after_ms {
                Some(0) => {}
                Some(wait) => wait_for_job(&job, Some(Duration::from_millis(wait))).await,
                None => wait_for_job(&job, None).await,
            }
            let snapshot = job_snapshot(&job, None).await;
            match snapshot["status"].as_str() {
                _ if inspect => snapshot,
                Some("completed") => snapshot.get("result").cloned().unwrap_or(Value::Null),
                Some("failed") => compute_error(
                    "compute_failed",
                    snapshot["error"].as_str().unwrap_or("computation failed"),
                ),
                Some("cancelled") => compute_error("cancelled", "computation was cancelled"),
                _ => snapshot,
            }
        }
        "compute_poll" => {
            if !has_only(arguments, &["jobId", "waitMs", "output"]) {
                return compute_error("invalid_arguments", "compute_poll has unknown options");
            }
            let Some(job_id) = arguments
                .get("jobId")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            else {
                return compute_error("invalid_arguments", "jobId must be a non-empty string");
            };
            let wait_ms = match parse_poll_wait(arguments.get("waitMs")) {
                Ok(value) => value,
                Err(message) => return compute_error("invalid_arguments", message),
            };
            let output = match parse_output_request(arguments.get("output")) {
                Ok(value) => value,
                Err(message) => return compute_error("invalid_arguments", message),
            };
            let Some(job) = jobs.lock().await.get(job_id).cloned() else {
                return compute_error("job_not_found", "unknown compute job");
            };
            if wait_ms > 0 {
                wait_for_job(&job, Some(Duration::from_millis(wait_ms))).await;
            }
            job_snapshot(&job, output).await
        }
        "compute_cancel" => {
            if !has_only(arguments, &["jobId"]) {
                return compute_error("invalid_arguments", "compute_cancel has unknown options");
            }
            let Some(job_id) = arguments
                .get("jobId")
                .and_then(Value::as_str)
                .filter(|v| !v.is_empty())
            else {
                return compute_error("invalid_arguments", "jobId must be a non-empty string");
            };
            let Some(job) = jobs.lock().await.get(job_id).cloned() else {
                return compute_error("job_not_found", "unknown compute job");
            };
            if job.state.lock().await.status == ComputeStatus::Running {
                job.cancellation.cancel();
                wait_for_job(&job, None).await;
            }
            job_snapshot(&job, None).await
        }
        _ => compute_error("unsupported_tool", "provider requested an unsupported tool"),
    }
}

fn has_only(arguments: &serde_json::Map<String, Value>, allowed: &[&str]) -> bool {
    arguments.keys().all(|key| allowed.contains(&key.as_str()))
}

fn optional_nonnegative(value: Option<&Value>) -> std::result::Result<Option<u64>, &'static str> {
    match value {
        None => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or("value must be a non-negative integer"),
    }
}

fn parse_poll_wait(value: Option<&Value>) -> std::result::Result<u64, String> {
    let value = optional_nonnegative(value)
        .map_err(str::to_owned)?
        .unwrap_or(0);
    if value > MAX_POLL_WAIT_MS {
        return Err(format!("waitMs must not exceed {MAX_POLL_WAIT_MS}"));
    }
    Ok(value)
}

fn parse_output_request(
    value: Option<&Value>,
) -> std::result::Result<Option<(String, u64, usize)>, &'static str> {
    let Some(value) = value else { return Ok(None) };
    let Some(output) = value.as_object() else {
        return Err("output must be an object");
    };
    if !has_only(output, &["capabilityId", "bytes"]) {
        return Err("output has unknown options");
    }
    let Some(id) = output
        .get("capabilityId")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty())
    else {
        return Err("output.capabilityId must be a non-empty string");
    };
    let requested_bytes = match output.get("bytes") {
        None => DEFAULT_CAPABILITY_OUTPUT_BYTES as u64,
        Some(value) => value
            .as_u64()
            .filter(|value| *value > 0)
            .ok_or("output.bytes must be a positive integer")?,
    };
    Ok(Some((
        id.to_owned(),
        requested_bytes,
        usize::try_from(requested_bytes)
            .unwrap_or(usize::MAX)
            .min(MAX_REQUESTED_CAPABILITY_OUTPUT_BYTES),
    )))
}

fn compute_error(code: &str, message: impl std::fmt::Display) -> Value {
    json!({ "error": { "code": code, "message": message.to_string() } })
}

#[derive(Debug)]
struct ComputeSource {
    code: String,
    name: String,
    input: Option<Value>,
}

async fn resolve_compute_source(
    arguments: &serde_json::Map<String, Value>,
    workspace: &Path,
    cancellation: &CancellationToken,
) -> std::result::Result<ComputeSource, String> {
    let has_code = arguments.contains_key("code");
    let has_path = arguments.contains_key("path");
    if has_code == has_path {
        return Err("exactly one of code or path must be supplied".into());
    }
    let input = arguments.get("input").cloned();
    if has_code {
        let code = arguments["code"]
            .as_str()
            .ok_or("code must be a string")?
            .to_owned();
        return Ok(ComputeSource {
            code,
            name: "<phi:compute>".into(),
            input,
        });
    }
    let path = arguments["path"]
        .as_str()
        .filter(|path| !path.is_empty())
        .ok_or("path must be a non-empty string")?;
    let path = PathBuf::from(path);
    let path = if path.is_absolute() {
        path
    } else {
        workspace.join(path)
    };
    if cancellation.is_cancelled() {
        return Err("compute script loading was cancelled".into());
    }
    let display = path.display().to_string();
    let loading_cancellation = cancellation.clone();
    let mut loading = tokio::task::spawn_blocking(move || {
        let check_cancelled = || {
            if loading_cancellation.is_cancelled() {
                Err("compute script loading was cancelled".to_owned())
            } else {
                Ok(())
            }
        };
        check_cancelled()?;
        let path = path
            .canonicalize()
            .map_err(|error| format!("cannot resolve compute script {display}: {error}"))?;
        check_cancelled()?;
        let mut file = open_compute_script(&path)
            .map_err(|error| format!("cannot read compute script {}: {error}", path.display()))?;
        let metadata = file.metadata().map_err(|error| {
            format!("cannot inspect compute script {}: {error}", path.display())
        })?;
        if !metadata.is_file() {
            return Err(format!(
                "compute script is not a regular file: {}",
                path.display()
            ));
        }
        let mut bytes = Vec::new();
        let mut chunk = [0; 64 * 1024];
        loop {
            check_cancelled()?;
            let read = file.read(&mut chunk).map_err(|error| {
                format!("cannot read compute script {}: {error}", path.display())
            })?;
            if read == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..read]);
        }
        check_cancelled()?;
        let code = String::from_utf8(bytes)
            .map_err(|_| format!("compute script is not valid UTF-8: {}", path.display()))?;
        Ok::<_, String>((path, code))
    });
    let (path, code) = tokio::select! {
        biased;
        _ = cancellation.cancelled() => {
            loading.abort();
            let _ = loading.await;
            return Err("compute script loading was cancelled".into());
        },
        result = &mut loading => result
            .map_err(|error| format!("compute script loader stopped: {error}"))??,
    };
    Ok(ComputeSource {
        code,
        name: path.display().to_string(),
        input,
    })
}

fn open_compute_script(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.open(path)
}

fn spawn_isolated_worker<T, F>(run: F) -> tokio::task::JoinHandle<Result<T>>
where
    T: Send + 'static,
    F: FnOnce(&tokio::runtime::Runtime) -> Result<T> + Send + 'static,
{
    let (completed, completion) = tokio::sync::oneshot::channel();
    let worker = std::thread::Builder::new()
        .name("phi-compute".into())
        .spawn(move || {
            let result = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .context("build compute runtime")
                .and_then(|runtime| run(&runtime));
            let _ = completed.send(result);
        });
    tokio::spawn(async move {
        let worker = worker.context("start compute worker")?;
        let result = completion.await.context("compute worker stopped");
        worker
            .join()
            .map_err(|_| anyhow::Error::msg("compute worker panicked"))?;
        result?
    })
}

#[allow(clippy::too_many_arguments)]
fn spawn_compute(
    job: Arc<ComputeJob>,
    host: Arc<PluginHost>,
    registry: Registry,
    options: RunOptions,
    state: SessionState,
    session_id: String,
    source: ComputeSource,
    completed: mpsc::UnboundedSender<ComputeCompletion>,
    runtime_events: mpsc::UnboundedSender<RuntimeEvent>,
) {
    let session_log = home_for_config(&options.config_path)
        .ok()
        .and_then(|home| phi_core::session::Session::open(&home.sessions(), &session_id).ok());
    tokio::spawn(async move {
        let (capability_tx, mut capability_rx) = mpsc::unbounded_channel();
        let child_host = Arc::clone(&host);
        let child_registry = registry.clone();
        let child_workspace = options.workspace.clone();
        let child_model = state.model.clone();
        let child_reasoning = state.reasoning.clone();
        let child_service_tier = state.service_tier.clone();
        let child_observer = options.observability.clone();
        let parent_session_id = session_id.clone();
        let core_handler: phi_js::CoreCapabilityHandler =
            Arc::new(move |name, arguments, emit, cancellation| {
                let host = Arc::clone(&child_host);
                let registry = child_registry.clone();
                let workspace = child_workspace.clone();
                let model = child_model.clone();
                let reasoning = child_reasoning.clone();
                let service_tier = child_service_tier.clone();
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
                        Some(emit),
                    )
                    .await
                })
            });
        let core_values = HashMap::from([(
            "phi.session".into(),
            json!({
                "id": session_id, "cwd": options.workspace, "model": state.model,
                "reasoning": state.reasoning, "serviceTier": state.service_tier,
            }),
        )]);
        let execution_host = Arc::clone(&host);
        let execution_capabilities = registry.capabilities.clone();
        let direct_exec = registry.exposures.direct_exec;
        let execution_cancellation = job.cancellation.clone();
        let mut execution = spawn_isolated_worker(move |runtime| {
            runtime.block_on(phi_js::execute_with_dispatcher_source(
                execution_host,
                phi_js::ExecutionCapabilities {
                    specs: &execution_capabilities,
                    direct_exec,
                },
                core_values,
                &source.code,
                &source.name,
                source.input.as_ref(),
                &execution_cancellation,
                Some(capability_tx),
                Some(core_handler),
            ))
        });
        let result = loop {
            tokio::select! {
                result = &mut execution => break result
                    .context("compute worker stopped")
                    .and_then(|result| result),
                Some(event) = capability_rx.recv() => update_job_capability(&job, &event, &runtime_events, session_log.as_ref()).await,
            }
        };
        while let Ok(event) = capability_rx.try_recv() {
            update_job_capability(&job, &event, &runtime_events, session_log.as_ref()).await;
        }
        let mut forced_completions = Vec::new();
        let mut inner = job.state.lock().await;
        inner.duration_ms = Some(elapsed_ms(job.started));
        if job.cancellation.is_cancelled() {
            inner.status = ComputeStatus::Cancelled;
            inner.error = Some("computation was cancelled".into());
            for capability in &mut inner.capabilities {
                if capability.status == "running" {
                    capability.status = "cancelled";
                    capability.duration_ms = Some(
                        capability
                            .started
                            .elapsed()
                            .as_millis()
                            .min(u128::from(u64::MAX)) as u64,
                    );
                    forced_completions.push((
                        capability.id.clone(),
                        capability.name.clone(),
                        capability.duration_ms.unwrap_or(0),
                        Some("cancelled".to_owned()),
                    ));
                }
            }
        } else {
            match result {
                Ok(value) => {
                    inner.status = ComputeStatus::Completed;
                    let base = base_job_snapshot(&job, &inner);
                    let result_limit = poll_result_limit(&base);
                    let (value, _) =
                        limit_compute_output_to(value, result_limit).unwrap_or_else(|error| {
                            (compute_error("serialization_failed", error), String::new())
                        });
                    inner.result = Some(value);
                }
                Err(error) => {
                    inner.status = ComputeStatus::Failed;
                    inner.error = Some(compact_inline(&format!("{error:#}"), 1024));
                    for capability in &mut inner.capabilities {
                        if capability.status == "running" {
                            capability.status = "failed";
                            capability.duration_ms = Some(
                                capability
                                    .started
                                    .elapsed()
                                    .as_millis()
                                    .min(u128::from(u64::MAX))
                                    as u64,
                            );
                            forced_completions.push((
                                capability.id.clone(),
                                capability.name.clone(),
                                capability.duration_ms.unwrap_or(0),
                                Some("computation failed".to_owned()),
                            ));
                        }
                    }
                }
            }
        }
        drop(inner);
        for (call_id, name, duration_ms, error) in forced_completions {
            let event = RuntimeEvent::CapabilityCompleted {
                execution_id: job.execution_id.clone(),
                call_id,
                name,
                duration_ms,
                error,
            };
            if let Some(session) = &session_log {
                let _ = session.append(&event);
            }
            let _ = runtime_events.send(event);
        }
        job.changed.notify_waiters();
        let snapshot = job_snapshot(&job, None).await;
        let _ = completed.send(ComputeCompletion {
            job_id: job.id.clone(),
            snapshot,
        });
    });
}

async fn update_job_capability(
    job: &ComputeJob,
    event: &ExecutionEvent,
    runtime_events: &mpsc::UnboundedSender<RuntimeEvent>,
    session: Option<&phi_core::session::Session>,
) {
    let mut state = job.state.lock().await;
    match event {
        ExecutionEvent::CapabilityStarted {
            call_id,
            name,
            arguments,
        } => {
            let visible_name = visible_capability_name(name);
            let visible_name = compact_utf8_bytes(visible_name, MAX_CAPABILITY_METADATA_BYTES);
            let label = compact_utf8_bytes(
                &capability_label(&visible_name, arguments),
                MAX_CAPABILITY_METADATA_BYTES,
            );
            state.capabilities.push(CapabilityInvocation {
                id: call_id.clone(),
                name: visible_name.clone(),
                label: label.clone(),
                started: Instant::now(),
                duration_ms: None,
                status: "running",
                output: VecDeque::new(),
                output_bytes: 0,
                overwritten: false,
            });
            let event = RuntimeEvent::CapabilityStarted {
                execution_id: job.execution_id.clone(),
                call_id: call_id.clone(),
                name: visible_name,
                label,
            };
            if let Some(session) = session {
                let _ = session.append(&event);
            }
            let _ = runtime_events.send(event);
        }
        ExecutionEvent::CapabilityCompleted {
            call_id,
            name,
            duration_ms,
            error,
        } => {
            if let Some(capability) = state
                .capabilities
                .iter_mut()
                .find(|value| value.id == *call_id)
            {
                capability.duration_ms = Some(*duration_ms);
                capability.status = if job.cancellation.is_cancelled() {
                    "cancelled"
                } else if error.is_some() {
                    "failed"
                } else {
                    "completed"
                };
            }
            let event = RuntimeEvent::CapabilityCompleted {
                execution_id: job.execution_id.clone(),
                call_id: call_id.clone(),
                name: visible_capability_name(name).into(),
                duration_ms: *duration_ms,
                error: error.as_ref().map(|value| compact_inline(value, 240)),
            };
            if let Some(session) = session {
                let _ = session.append(&event);
            }
            let _ = runtime_events.send(event);
        }
        ExecutionEvent::CapabilityOutput {
            call_id,
            channel,
            data,
        } => {
            if let Some(capability) = state
                .capabilities
                .iter_mut()
                .find(|value| value.id == *call_id)
            {
                push_capability_output(capability, channel, data);
            }
        }
    }
    drop(state);
    job.changed.notify_waiters();
}

fn push_capability_output(capability: &mut CapabilityInvocation, channel: &str, data: &str) {
    if data.is_empty() {
        return;
    }
    let channel = if channel == "stderr" {
        OutputChannel::Stderr
    } else {
        OutputChannel::Stdout
    };
    capability.output.push_back(OutputChunk {
        channel,
        data: data.to_owned(),
    });
    capability.output_bytes += data.len();
    while capability.output_bytes > MAX_CAPABILITY_OUTPUT_BYTES {
        let excess = capability.output_bytes - MAX_CAPABILITY_OUTPUT_BYTES;
        let Some(front) = capability.output.front_mut() else {
            break;
        };
        if front.data.len() <= excess {
            capability.output_bytes -= front.data.len();
            capability.output.pop_front();
        } else {
            let split = utf8_prefix_at_least(&front.data, excess);
            front.data.drain(..split);
            capability.output_bytes -= split;
        }
        capability.overwritten = true;
    }
}

fn utf8_prefix_at_least(value: &str, bytes: usize) -> usize {
    let mut index = bytes.min(value.len());
    while index < value.len() && !value.is_char_boundary(index) {
        index += 1;
    }
    index
}

fn utf8_suffix_at_most(value: &str, bytes: usize) -> &str {
    let mut index = value.len().saturating_sub(bytes);
    while index < value.len() && !value.is_char_boundary(index) {
        index += 1;
    }
    &value[index..]
}

fn compact_utf8_bytes(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_owned();
    }
    let suffix = "…";
    let mut end = max_bytes.saturating_sub(suffix.len()).min(value.len());
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{suffix}", &value[..end])
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64
}

async fn wait_for_job(job: &ComputeJob, timeout: Option<Duration>) {
    let wait = async {
        loop {
            let notified = job.changed.notified();
            if job.state.lock().await.status != ComputeStatus::Running {
                break;
            }
            notified.await;
        }
    };
    if let Some(timeout) = timeout {
        let _ = tokio::time::timeout(timeout, wait).await;
    } else {
        wait.await;
    }
}

async fn job_snapshot(job: &ComputeJob, output: Option<(String, u64, usize)>) -> Value {
    let state = job.state.lock().await;
    if let Some((id, requested_bytes, bytes)) = output {
        let Some(capability) = state.capabilities.iter().find(|value| value.id == id) else {
            return compute_error("capability_not_found", "unknown capability invocation");
        };
        let mut low = 0;
        let mut high = bytes;
        let mut selected = capability_output_snapshot(job, &state, capability, requested_bytes, 0);
        while low <= high {
            let candidate_bytes = low + (high - low) / 2;
            let candidate = capability_output_snapshot(
                job,
                &state,
                capability,
                requested_bytes,
                candidate_bytes,
            );
            if serde_json::to_vec(&candidate)
                .is_ok_and(|value| value.len() <= MAX_COMPUTE_OUTPUT_BYTES)
            {
                selected = candidate;
                low = candidate_bytes.saturating_add(1);
            } else if candidate_bytes == 0 {
                break;
            } else {
                high = candidate_bytes - 1;
            }
        }
        return selected;
    }
    let mut snapshot = base_job_snapshot(job, &state);
    if let Some(result) = &state.result {
        snapshot["result"] = result.clone();
    }
    if let Some(error) = &state.error {
        snapshot["error"] = Value::String(error.clone());
    }
    snapshot
}

fn capability_output_snapshot(
    job: &ComputeJob,
    state: &ComputeJobState,
    capability: &CapabilityInvocation,
    requested_bytes: u64,
    selection_bytes: usize,
) -> Value {
    let mut snapshot = json!({
        "jobId": job.id,
        "status": state.status.as_str(),
        "capability": {
            "id": capability.id,
            "name": compact_utf8_bytes(&capability.name, MAX_CAPABILITY_METADATA_BYTES),
            "label": compact_utf8_bytes(&capability.label, MAX_CAPABILITY_METADATA_BYTES),
            "status": capability.status,
            "durationMs": capability
                .duration_ms
                .unwrap_or_else(|| elapsed_ms(capability.started)),
        },
    });
    let mut remaining = selection_bytes;
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    for chunk in capability.output.iter().rev() {
        if remaining == 0 {
            break;
        }
        let selected = utf8_suffix_at_most(&chunk.data, remaining);
        remaining = remaining.saturating_sub(selected.len());
        match chunk.channel {
            OutputChannel::Stdout => stdout.push(selected),
            OutputChannel::Stderr => stderr.push(selected),
        }
    }
    stdout.reverse();
    stderr.reverse();
    let selected_bytes = selection_bytes - remaining;
    snapshot["output"] = json!({
        "capabilityId": capability.id, "stdout": stdout.concat(), "stderr": stderr.concat(),
        "overwritten": capability.overwritten, "omitted": capability.output_bytes > selected_bytes,
        "retainedBytes": capability.output_bytes, "selectedBytes": selected_bytes,
        "requestedBytes": requested_bytes,
        "requestCapped": selection_bytes
            < usize::try_from(requested_bytes).unwrap_or(usize::MAX),
    });
    snapshot
}

fn base_job_snapshot(job: &ComputeJob, state: &ComputeJobState) -> Value {
    let total_capabilities = state.capabilities.len();
    let running_capabilities = state
        .capabilities
        .iter()
        .filter(|capability| capability.status == "running")
        .count();
    let mut visible = state
        .capabilities
        .iter()
        .rev()
        .take(MAX_VISIBLE_CAPABILITIES)
        .collect::<Vec<_>>();
    visible.sort_by_key(|capability| capability.started);
    let capabilities = visible.into_iter().map(|capability| json!({
        "id": capability.id,
        "name": compact_utf8_bytes(&capability.name, MAX_CAPABILITY_METADATA_BYTES),
        "label": compact_utf8_bytes(&capability.label, MAX_CAPABILITY_METADATA_BYTES),
        "status": capability.status,
        "durationMs": capability.duration_ms.unwrap_or_else(|| elapsed_ms(capability.started)),
    })).collect::<Vec<_>>();
    json!({
        "jobId": job.id, "status": state.status.as_str(),
        "durationMs": state.duration_ms.unwrap_or_else(|| elapsed_ms(job.started)),
        "capabilities": capabilities,
        "capabilityCounts": { "total": total_capabilities, "running": running_capabilities },
        "capabilitiesOmitted": total_capabilities.saturating_sub(MAX_VISIBLE_CAPABILITIES),
    })
}

fn poll_result_limit(snapshot: &Value) -> usize {
    let base_bytes =
        serde_json::to_vec(snapshot).map_or(MAX_COMPUTE_OUTPUT_BYTES, |value| value.len());
    MAX_COMPUTE_OUTPUT_BYTES.saturating_sub(base_bytes.saturating_add(POLL_ENVELOPE_RESERVE_BYTES))
}

#[derive(Clone, Debug, PartialEq)]
struct ComputeCompletion {
    job_id: String,
    snapshot: Value,
}

fn compute_completion_message(completion: &ComputeCompletion) -> Value {
    json!({
        "kind": "notification",
        "name": "compute.completed",
        "content": completion.snapshot.to_string(),
    })
}

enum DetachedWake {
    Pending,
    Completion(Option<ComputeCompletion>),
    Steering(Option<Vec<String>>),
}

#[derive(Default)]
struct DetachedInputs {
    completed: Vec<ComputeCompletion>,
    steering: Vec<String>,
    channel_closed: bool,
}

fn drain_detached_inputs(
    wake: DetachedWake,
    completed: &mut mpsc::UnboundedReceiver<ComputeCompletion>,
    steering: &mut mpsc::UnboundedReceiver<Vec<String>>,
) -> DetachedInputs {
    let mut batch = DetachedInputs::default();
    match wake {
        DetachedWake::Pending => {}
        DetachedWake::Completion(Some(completion)) => batch.completed.push(completion),
        DetachedWake::Steering(Some(messages)) => batch.steering.extend(messages),
        DetachedWake::Completion(None) | DetachedWake::Steering(None) => {
            batch.channel_closed = true;
        }
    }
    while let Ok(job_id) = completed.try_recv() {
        batch.completed.push(job_id);
    }
    while let Ok(messages) = steering.try_recv() {
        batch.steering.extend(messages);
    }
    batch
}

struct DetachedArbitration {
    resume: bool,
    channel_closed: bool,
}

#[allow(clippy::too_many_arguments)]
fn arbitrate_detached_inputs(
    wake: DetachedWake,
    completed: &mut mpsc::UnboundedReceiver<ComputeCompletion>,
    steering: &mut mpsc::UnboundedReceiver<Vec<String>>,
    detached_jobs: &mut HashSet<String>,
    session: &phi_core::session::Session,
    state: &mut SessionState,
    events: &mpsc::UnboundedSender<RuntimeEvent>,
) -> Result<DetachedArbitration> {
    let batch = drain_detached_inputs(wake, completed, steering);
    let mut resume = false;
    for completion in batch.completed {
        if detached_jobs.remove(&completion.job_id) {
            send(
                events,
                RuntimeEvent::ComputeCompleted {
                    job_id: completion.job_id.clone(),
                },
            )?;
            state.messages.push(compute_completion_message(&completion));
            resume = true;
        }
    }
    if !batch.steering.is_empty() {
        send(
            events,
            RuntimeEvent::QueuedMessagesInjected {
                contents: batch.steering.clone(),
            },
        )?;
        for content in batch.steering {
            append_user_message_without_save(session, state, events, content)?;
        }
        resume = true;
    }
    if resume {
        session.save_state(&serde_json::to_string(state)?)?;
    }
    Ok(DetachedArbitration {
        resume,
        channel_closed: batch.channel_closed,
    })
}

fn append_user_message(
    session: &phi_core::session::Session,
    state: &mut SessionState,
    events: &mpsc::UnboundedSender<RuntimeEvent>,
    content: String,
) -> Result<()> {
    append_user_message_without_save(session, state, events, content)?;
    session.save_state(&serde_json::to_string(state)?)
}

fn append_user_message_without_save(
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
    Ok(())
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
    profile: Option<String>,
}

fn parse_child_request(arguments: Value) -> std::result::Result<ChildRequest, String> {
    let object = arguments
        .as_object()
        .ok_or_else(|| agent_error("invalid_schema", "agent arguments must be an object"))?;
    if let Some(unknown) = object
        .keys()
        .find(|key| !matches!(key.as_str(), "prompt" | "label" | "output" | "profile"))
    {
        return Err(agent_error(
            "invalid_schema",
            format!("unknown agent option: {unknown}"),
        ));
    }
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
    let profile = match object.get("profile") {
        None | Some(Value::Null) => None,
        Some(Value::String(profile)) if !profile.is_empty() => Some(profile.clone()),
        Some(Value::String(_)) => {
            return Err(agent_error(
                "invalid_schema",
                "profile must be a non-empty string",
            ));
        }
        Some(_) => {
            return Err(agent_error("invalid_schema", "profile must be a string"));
        }
    };
    Ok(ChildRequest {
        prompt,
        label,
        output,
        profile,
    })
}

#[allow(clippy::too_many_arguments)]
async fn run_child_agent(
    host: Arc<PluginHost>,
    mut registry: Registry,
    workspace: PathBuf,
    inherited_model: String,
    inherited_reasoning: String,
    inherited_service_tier: String,
    arguments: Value,
    cancellation: &CancellationToken,
    observer: Option<Observability>,
    parent_session_id: &str,
    output: Option<phi_js::CapabilityEmitter>,
) -> std::result::Result<Value, String> {
    let request = parse_child_request(arguments)?;
    let (model, reasoning, service_tier) = if let Some(name) = &request.profile {
        let profile = registry
            .agent_profiles
            .iter()
            .find(|profile| profile.name == *name)
            .ok_or_else(|| {
                agent_error("invalid_profile", format!("unknown agent profile: {name}"))
            })?;
        (
            profile.model.clone(),
            profile.reasoning.clone(),
            profile.service_tier.clone(),
        )
    } else {
        (inherited_model, inherited_reasoning, inherited_service_tier)
    };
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
                "profile": request.profile,
                "model": model,
                "reasoning": reasoning,
                "service_tier": service_tier,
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
        output.as_ref(),
    )
    .await;
    if let (Err(error), Some(output)) = (&result, &output) {
        output("stderr", format!("{error}\n"));
    }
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
    output: Option<&phi_js::CapabilityEmitter>,
) -> std::result::Result<Value, String> {
    let child_cancellation = cancellation.child_token();
    let jobs = Arc::new(Mutex::new(HashMap::new()));
    let result = child_agent_loop_inner(
        host,
        registry,
        workspace,
        child_id,
        model,
        reasoning,
        service_tier,
        prompt,
        output_schema,
        &child_cancellation,
        output,
        Arc::clone(&jobs),
    )
    .await;
    child_cancellation.cancel();
    let jobs = jobs.lock().await.values().cloned().collect::<Vec<_>>();
    for job in jobs {
        wait_for_job(&job, None).await;
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn child_agent_loop_inner(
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
    output: Option<&phi_js::CapabilityEmitter>,
    jobs: Arc<Mutex<HashMap<String, Arc<ComputeJob>>>>,
) -> std::result::Result<Value, String> {
    let mut messages = vec![json!({
        "kind": "message",
        "role": "user",
        "content": prompt,
    })];
    let (completed, mut completed_rx) = mpsc::unbounded_channel::<ComputeCompletion>();
    let (runtime_events, _runtime_events_rx) = mpsc::unbounded_channel();
    let mut detached_jobs = HashSet::new();
    let child_options = RunOptions {
        workspace: workspace.to_owned(),
        config_path: workspace.join(".phi-child-runtime"),
        session_id: None,
        output_schema: None,
        observability: None,
    };
    let child_state = SessionState {
        messages: Vec::new(),
        model: model.to_owned(),
        reasoning: reasoning.to_owned(),
        service_tier: service_tier.to_owned(),
        compactions: 0,
    };
    loop {
        if cancellation.is_cancelled() {
            return Err(agent_error("cancelled", "parent call was cancelled"));
        }
        while let Ok(completion) = completed_rx.try_recv() {
            if detached_jobs.remove(&completion.job_id) {
                messages.push(compute_completion_message(&completion));
            }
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
                Ok(HostEvent::Event { name, value }) => {
                    if matches!(name.as_str(), "commentary_delta" | "model_delta")
                        && let (Some(output), Some(text)) = (output, value.as_str())
                    {
                        output("stdout", text.to_owned());
                    }
                }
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
            if !detached_jobs.is_empty() {
                loop {
                    tokio::select! {
                        _ = cancellation.cancelled() => {
                            return Err(agent_error("cancelled", "parent call was cancelled"));
                        }
                        completed = completed_rx.recv() => {
                            let Some(completion) = completed else {
                                return Err(agent_error(
                                    "provider_failure",
                                    "compute completion channel stopped",
                                ));
                            };
                            if detached_jobs.remove(&completion.job_id) {
                                messages.push(compute_completion_message(&completion));
                                break;
                            }
                        }
                    }
                }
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
            if !matches!(
                call.name.as_str(),
                "compute" | "compute_poll" | "compute_cancel"
            ) {
                return Err(agent_error(
                    "provider_failure",
                    format!("provider requested unsupported tool: {}", call.name),
                ));
            }
            let arguments = serde_json::from_str(&call.arguments).map_err(|error| {
                agent_error(
                    "provider_failure",
                    format!("invalid {} arguments: {error}", call.name),
                )
            })?;
            let value = handle_compute_tool(
                &call.name,
                arguments,
                Arc::clone(&host),
                registry,
                &child_options,
                &child_state,
                child_id,
                &call.call_id,
                cancellation,
                Arc::clone(&jobs),
                completed.clone(),
                runtime_events.clone(),
            )
            .await;
            if value["status"] == "running"
                && let Some(job_id) = value["jobId"].as_str()
            {
                detached_jobs.insert(job_id.to_owned());
            }
            if cancellation.is_cancelled() {
                return Err(agent_error("cancelled", "parent call was cancelled"));
            }
            let (_, text) = limit_compute_output(value, &[])
                .map_err(|error| agent_error("provider_failure", format!("{error:#}")))?;
            messages.push(json!({
                "kind": "tool_result",
                "call_id": call.call_id,
                "name": call.name,
                "content": text,
            }));
        }
    }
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
        exposures: phi_js::RegistryExposures { direct_exec: false },
        capabilities: Vec::new(),
        models: Vec::new(),
        agent_profiles: Vec::new(),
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

fn agent_capability(profiles: &[phi_js::AgentProfileSpec]) -> phi_js::CapabilitySpec {
    let (signature, profile_documentation) = if profiles.is_empty() {
        ("agent(prompt, { label?, output? })", String::new())
    } else {
        let catalog = profiles
            .iter()
            .map(|profile| {
                format!(
                    "- {} — {}",
                    serde_json::to_string(&profile.name).expect("profile name serializes"),
                    profile.description
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        (
            "agent(prompt, { label?, output?, profile? })",
            format!(
                " Omit profile to inherit the current model settings. Configured profiles:\n{catalog}"
            ),
        )
    };
    phi_js::CapabilitySpec {
        name: "agent.run".into(),
        signature: signature.into(),
        description: format!(
            "Run an isolated subagent; subagents cannot spawn subagents.{profile_documentation}"
        ),
        returns: "A string, or parsed JSON when output is supplied.".into(),
        errors: if profiles.is_empty() {
            "Fails on provider, cancellation, schema, or output errors.".into()
        } else {
            "Fails on an unknown profile, provider, cancellation, schema, or output error.".into()
        },
    }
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
        "You are Phi, a code-mode agent. Your tools are `compute`, `compute_poll`, and `compute_cancel`. \
Inline compute code and saved compute scripts contain JavaScript statements forming an async function \
body, never shell syntax. \
Write in standards-informed plain language, drawing on ISO 24495-1, ASD-STE100 writing principles, \
and WCAG/COGA guidance. Be concise by default. Lead with the answer or next action. Use familiar, \
concrete words, active voice, and short sentences and paragraphs. Preserve necessary technical \
terms and define them once. Match detail to the request; expand only when requested or required for \
correctness or safety. Remove preambles, repetition, idioms, tangents, and vague wording. Use \
headings and lists only when they improve scanning. Before sending, revise the response against \
these rules. Ensure the answer or action comes first and every sentence serves the user's goal. Put \
one action in each numbered step. If work remains, end with one clear next action. Return only the \
revised response. \
Keep working until the user's objective is complete. Send progress as commentary. When a compute \
job detaches and no useful independent work remains, end the current response to suspend. Do not \
call `compute_poll` merely to wait, repeatedly, or on a timer. Phi keeps the session open and \
invokes you again with a `compute.completed` notification containing the default terminal poll \
payload; use it directly instead of polling. After notification, call `compute_poll` only to \
request capability output. \
Suspending for a detached job is not the final answer to the user. Emit a user-facing \
final answer only when the objective is complete or a concrete blocker requires user input. Do not \
launch another agent harness, including Codex or Phi, through `exec` to delegate the task. \
Use the frozen global APIs below for every external action. For example, call \
`await web.search({{query: \"...\"}})` for web search or \
`await exec({{command: \"...\"}})` when JavaScript needs to run a shell command. \
Imports and ambient runtime APIs are unavailable. Use Promise.all for independent calls. \
Use model inference for uncertainty and judgment. Turn resolved uncertainty into explicit criteria \
for code, then keep deterministically implied continuation—gathering, transformation, authorized \
action, verification, and raw intermediates—in one compute script when practical. Return to the \
model with compact evidence when semantic judgment, ambiguity, unexpected results, or safety \
boundaries require inference; ask the operator when authorization or unresolved intent requires \
it. Return only compact JSON-compatible results.\n\n\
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

fn limit_compute_output(result: Value, capabilities: &[String]) -> Result<(Value, String)> {
    limit_compute_output_with_capabilities(result, MAX_COMPUTE_OUTPUT_BYTES, capabilities)
}

fn limit_compute_output_to(result: Value, limit: usize) -> Result<(Value, String)> {
    limit_compute_output_with_capabilities(result, limit, &[])
}

fn limit_compute_output_with_capabilities(
    result: Value,
    limit: usize,
    capabilities: &[String],
) -> Result<(Value, String)> {
    let text = serde_json::to_string(&result)?;
    if text.len() <= limit {
        return Ok((result, text));
    }
    let actual_bytes = text.len();
    let result = json!({
        "error": {
            "code": "compute_output_too_large",
            "message": format!(
                "compute result is {actual_bytes} bytes; the limit is {limit} bytes"
            ),
            "limitBytes": limit,
            "actualBytes": actual_bytes,
            "capabilities": capabilities,
            "guidance": "Filter, summarize, paginate, or read a narrower range, then retry."
        }
    });
    let text = serde_json::to_string(&result)?;
    Ok((result, text))
}

fn capability_label(name: &str, arguments: &Value) -> String {
    if matches!(name, "exec" | "agent") {
        return arguments
            .get("label")
            .and_then(Value::as_str)
            .map(|label| format!("{name} {}", compact_inline(label, 72)))
            .unwrap_or_else(|| name.to_owned());
    }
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

fn visible_capability_name(name: &str) -> &str {
    match name {
        "process.exec" => "exec",
        "agent.run" => "agent",
        _ => name,
    }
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
import processPlugin from "phi:process";

export default {
  model: "test-model",
  reasoning: "low",
  serviceTier: "default",
  agentProfiles: [{
    name: "careful custom",
    description: "Use the profile model with stronger reasoning.",
    model: "profile-model",
    reasoning: "high",
    serviceTier: "fast",
  }],
  plugins: [processPlugin(), {
    name: "test",
    instructions: "Child fixture instructions.",
    capabilities: [{
      name: "fixture.read",
      signature: "fixture.read()",
      description: "Read a fixture.",
      returns: "{ value }.",
      errors: "Never fails.",
      async run({ delayMs = 0 }, context) {
        context.emit("stdout", "started🙂");
        if (delayMs) await new Promise((resolve) => setTimeout(resolve, delayMs));
        context.emit("stderr", "finished");
        return { value: "isolated" };
      },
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
        if (prompt === "settings") {
          return {
            output: JSON.stringify({
              model: params.model,
              reasoning: params.reasoning,
              serviceTier: params.serviceTier,
            }),
            turnComplete: true,
            messages: [],
          };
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
        if (prompt === "drop-infinite" && results.length === 0) return {
          toolCalls: [{ callId: "drop-infinite", name: "compute", arguments: JSON.stringify({
            code: "while (true) {}",
          }) }], messages: [],
        };
        if (prompt?.startsWith("drop-exec:") && results.length === 0) return {
          toolCalls: [{ callId: "drop-exec", name: "compute", arguments: JSON.stringify({
            code: `return await exec({command: ${JSON.stringify(prompt.slice(10))}});`,
          }) }], messages: [],
        };
        if (prompt === "child-lifecycle") {
          if (results.length === 0) return {
            toolCalls: [{ callId: "detach", name: "compute", arguments: JSON.stringify({
              code: "return await fixture.read({delayMs: 100});", detachAfterMs: 0,
            }) }], messages: [],
          };
          if (results.length === 1) return {
            toolCalls: [{ callId: "poll", name: "compute_poll", arguments: JSON.stringify({
              jobId: JSON.parse(results[0].content).jobId, waitMs: 1000,
            }) }], messages: [],
          };
          return { output: results[1].content, turnComplete: true, messages: [] };
        }
        if (prompt === "child-cancel") {
          if (results.length === 0) return {
            toolCalls: [{ callId: "detach", name: "compute", arguments: JSON.stringify({
              code: "while (true) {}", detachAfterMs: 0,
            }) }], messages: [],
          };
          if (results.length === 1) return {
            toolCalls: [{ callId: "cancel", name: "compute_cancel", arguments: JSON.stringify({
              jobId: JSON.parse(results[0].content).jobId,
            }) }], messages: [],
          };
          return { output: results[1].content, turnComplete: true, messages: [] };
        }
        if (prompt === "child-detached-completion") {
          if (results.length === 0) return {
            toolCalls: [{ callId: "detach", name: "compute", arguments: JSON.stringify({
              code: "return await fixture.read({delayMs: 100});", detachAfterMs: 0,
            }) }], messages: [],
          };
          const notification = params.messages.find((message) =>
            message.kind === "notification" && message.name === "compute.completed"
          );
          const completion = notification &&
            JSON.parse(notification.content).status === "completed" &&
            JSON.parse(notification.content).result.value === "isolated";
          return {
            output: completion ? "detached completion handled" : "premature final",
            turnComplete: true,
            messages: [],
          };
        }
        if (prompt === "runtime-detached-steering") {
          if (results.length === 0) return {
            toolCalls: [{ callId: "detach-steering", name: "compute", arguments: JSON.stringify({
              code: "return await fixture.read({delayMs: 2000});", detachAfterMs: 0,
            }) }], messages: [],
          };
          const completion = params.messages.some((message) =>
            message.kind === "notification" && message.name === "compute.completed"
          );
          const guidance = params.messages.some((message) =>
            message.role === "user" && message.content === "resume before completion"
          );
          return {
            output: completion
              ? "completion handled after steering"
              : guidance
                ? "steering resumed before completion"
                : "waiting for detached compute",
            turnComplete: true,
            messages: [],
          };
        }
        if (prompt === "runtime-detached-boundary-race") {
          if (results.length === 0) return {
            toolCalls: [{
              callId: "detach-race", name: "compute", arguments: JSON.stringify({
                code: "return await fixture.read({delayMs: 50});", detachAfterMs: 0,
              }),
            }, {
              callId: "hold-boundary", name: "compute", arguments: JSON.stringify({
                code: "return await fixture.read({delayMs: 500});",
              }),
            }],
            messages: [],
          };
          const relevant = params.messages.filter((message) =>
            (message.kind === "notification" && message.name === "compute.completed") ||
            (message.role === "user" && message.content.startsWith("boundary guide "))
          );
          const ordered = relevant.length === 3 &&
            relevant[0].kind === "notification" &&
            relevant[1].content === "boundary guide 1" &&
            relevant[2].content === "boundary guide 2";
          return {
            output: ordered ? "boundary inputs ordered" : "boundary inputs out of order",
            turnComplete: true,
            messages: [],
          };
        }
        if (prompt === "runtime-detached-stream-boundary") {
          if (results.length === 0) return {
            toolCalls: [{
              callId: "detach-stream", name: "compute", arguments: JSON.stringify({
                code: "return await fixture.read({delayMs: 100});", detachAfterMs: 0,
              }),
            }],
            messages: [],
          };
          const completion = params.messages.some((message) =>
            message.kind === "notification" && message.name === "compute.completed"
          );
          if (!completion) {
            context.emit("model_delta", "streamed detached boundary");
            await new Promise((resolve) => setTimeout(resolve, 300));
          }
          return {
            output: completion
              ? "streamed completion handled"
              : "streamed detached boundary",
            turnComplete: true,
            messages: [],
          };
        }
        if (results.length === 0) {
          return {
            toolCalls: [{ callId: "first", name: "compute", arguments: JSON.stringify({ code: "return await fixture.read();" }) }],
            messages: [],
          };
        }
        if (results.length === 1) {
          return {
            toolCalls: [{ callId: "second", name: "compute", arguments: JSON.stringify({ code: "return {agentType: typeof agent, fixture: await fixture.read()};" }) }],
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
    }, {
      id: "profile-model",
      label: "profile-model",
      description: "profile test",
      provider: "test-provider",
      contextWindow: 10000,
      defaultReasoning: "medium",
      reasoning: ["medium", "high"],
      defaultServiceTier: "default",
      serviceTiers: ["default", "fast"],
      strictJsonSchemaCapable: true,
    }],
  }],
};
"#,
        )
        .unwrap();
        let import_map = state.path().join("import_map.json");
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        std::fs::write(
            &import_map,
            serde_json::to_vec(&json!({
                "imports": {
                    "phi:process": format!(
                        "file://{}",
                        root.join("plugins/process/plugin.js").display()
                    )
                }
            }))
            .unwrap(),
        )
        .unwrap();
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
            None,
        )
        .await
    }

    fn runtime_test_options(home: &tempfile::TempDir, cwd: &Path) -> RunOptions {
        RunOptions {
            workspace: cwd.to_owned(),
            config_path: home.path().join("config.js"),
            session_id: None,
            output_schema: None,
            observability: None,
        }
    }

    async fn isolate_top_level_runtime() -> tokio::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        let guard = LOCK.get_or_init(|| Mutex::new(())).lock().await;
        *host_slot().lock().await = None;
        guard
    }

    async fn take_events_and_drop(
        mut handle: Handle,
        ready: impl Fn(&RuntimeEvent) -> bool,
    ) -> mpsc::UnboundedReceiver<RuntimeEvent> {
        loop {
            let event = tokio::time::timeout(Duration::from_secs(3), handle.events.recv())
                .await
                .expect("runtime did not start")
                .expect("runtime channel closed before computation started");
            if ready(&event) {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let (_replacement_tx, replacement_rx) = mpsc::unbounded_channel();
        let events = std::mem::replace(&mut handle.events, replacement_rx);
        drop(handle);
        events
    }

    async fn await_runtime_channel_close(mut events: mpsc::UnboundedReceiver<RuntimeEvent>) {
        tokio::time::timeout(Duration::from_secs(4), async move {
            while events.recv().await.is_some() {}
        })
        .await
        .expect("dropped Handle did not terminate its runtime and event channel");
    }

    #[test]
    fn detached_input_batches_drain_completions_and_fifo_steering_once() {
        for completion_woke in [true, false] {
            let completion = |job_id: &str| ComputeCompletion {
                job_id: job_id.into(),
                snapshot: json!({ "jobId": job_id, "status": "completed" }),
            };
            let (completed_tx, mut completed_rx) = mpsc::unbounded_channel();
            let (steering_tx, mut steering_rx) = mpsc::unbounded_channel();
            let wake = if completion_woke {
                completed_tx.send(completion("job-2")).unwrap();
                steering_tx.send(vec!["guide-1".into()]).unwrap();
                steering_tx
                    .send(vec!["guide-2".into(), "guide-3".into()])
                    .unwrap();
                DetachedWake::Completion(Some(completion("job-1")))
            } else {
                completed_tx.send(completion("job-1")).unwrap();
                completed_tx.send(completion("job-2")).unwrap();
                steering_tx
                    .send(vec!["guide-2".into(), "guide-3".into()])
                    .unwrap();
                DetachedWake::Steering(Some(vec!["guide-1".into()]))
            };

            let batch = drain_detached_inputs(wake, &mut completed_rx, &mut steering_rx);

            assert_eq!(
                batch
                    .completed
                    .iter()
                    .map(|completion| completion.job_id.as_str())
                    .collect::<Vec<_>>(),
                ["job-1", "job-2"]
            );
            assert_eq!(batch.steering, ["guide-1", "guide-2", "guide-3"]);
            assert!(!batch.channel_closed);
            assert!(completed_rx.try_recv().is_err());
            assert!(steering_rx.try_recv().is_err());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn detached_runtime_resumes_on_steering_and_is_ready_only_at_terminal_finished() {
        let _runtime = isolate_top_level_runtime().await;
        tokio::task::LocalSet::new()
            .run_until(async {
                let cwd = tempfile::tempdir().unwrap();
                let (home, fixture_host, _) = child_test_host(cwd.path()).await;
                drop(fixture_host);
                let options = runtime_test_options(&home, cwd.path());
                let (events_tx, mut events_rx) = mpsc::unbounded_channel();
                let (steering_tx, steering_rx) = mpsc::unbounded_channel();
                let cancellation = CancellationToken::new();
                let run_cancellation = cancellation.clone();
                let running = tokio::task::spawn_local(async move {
                    run(
                        options,
                        vec!["runtime-detached-steering".into()],
                        &events_tx,
                        steering_rx,
                        &run_cancellation,
                    )
                    .await
                });
                let mut events = Vec::new();

                loop {
                    let event = tokio::time::timeout(Duration::from_secs(4), events_rx.recv())
                        .await
                        .expect("runtime did not reach detached wait")
                        .expect("runtime stopped before detached wait");
                    let waiting = matches!(
                        &event,
                        RuntimeEvent::Finished { content }
                            if content == "waiting for detached compute"
                    );
                    events.push(event);
                    if waiting {
                        break;
                    }
                }
                assert!(
                    events
                        .iter()
                        .any(|event| matches!(event, RuntimeEvent::ComputeDetached { .. }))
                );
                assert!(!events.iter().any(|event| matches!(
                    event,
                    RuntimeEvent::ActivityChanged { activity } if activity == "ready"
                )));

                steering_tx
                    .send(vec!["resume before completion".into()])
                    .unwrap();
                loop {
                    let event = tokio::time::timeout(Duration::from_secs(1), events_rx.recv())
                        .await
                        .expect("steering did not resume generation before compute completion")
                        .expect("runtime stopped after steering");
                    assert!(!matches!(event, RuntimeEvent::ComputeCompleted { .. }));
                    let resumed = matches!(
                        &event,
                        RuntimeEvent::Finished { content }
                            if content == "steering resumed before completion"
                    );
                    events.push(event);
                    if resumed {
                        break;
                    }
                }

                loop {
                    let event = tokio::time::timeout(Duration::from_secs(4), events_rx.recv())
                        .await
                        .expect("runtime did not finish after compute completion")
                        .expect("runtime stopped before terminal response");
                    let terminal = matches!(
                        &event,
                        RuntimeEvent::Finished { content }
                            if content == "completion handled after steering"
                    );
                    events.push(event);
                    if terminal {
                        break;
                    }
                }

                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(event, RuntimeEvent::ComputeCompleted { .. }))
                        .count(),
                    1
                );
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(
                            event,
                            RuntimeEvent::QueuedMessagesInjected { contents }
                                if contents == &["resume before completion"]
                        ))
                        .count(),
                    1
                );
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(
                            event,
                            RuntimeEvent::UserMessage { content }
                                if content == "resume before completion"
                        ))
                        .count(),
                    1
                );
                let terminal = events.len() - 1;
                assert!(matches!(
                    &events[terminal - 1],
                    RuntimeEvent::ActivityChanged { activity } if activity == "ready"
                ));
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(
                            event,
                            RuntimeEvent::ActivityChanged { activity } if activity == "ready"
                        ))
                        .count(),
                    1
                );
                running.await.unwrap().unwrap();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn detached_completion_precedes_fifo_steering_at_post_tool_boundary() {
        let _runtime = isolate_top_level_runtime().await;
        tokio::task::LocalSet::new()
            .run_until(async {
                let cwd = tempfile::tempdir().unwrap();
                let (home, fixture_host, _) = child_test_host(cwd.path()).await;
                drop(fixture_host);
                let options = runtime_test_options(&home, cwd.path());
                let (events_tx, mut events_rx) = mpsc::unbounded_channel();
                let (steering_tx, steering_rx) = mpsc::unbounded_channel();
                let cancellation = CancellationToken::new();
                let run_cancellation = cancellation.clone();
                let running = tokio::task::spawn_local(async move {
                    run(
                        options,
                        vec!["runtime-detached-boundary-race".into()],
                        &events_tx,
                        steering_rx,
                        &run_cancellation,
                    )
                    .await
                });
                let mut events = Vec::new();

                loop {
                    let event = tokio::time::timeout(Duration::from_secs(4), events_rx.recv())
                        .await
                        .expect("runtime did not detach the racing computation")
                        .expect("runtime stopped before detaching the racing computation");
                    let detached = matches!(event, RuntimeEvent::ComputeDetached { .. });
                    events.push(event);
                    if detached {
                        break;
                    }
                }
                steering_tx.send(vec!["boundary guide 1".into()]).unwrap();
                steering_tx.send(vec!["boundary guide 2".into()]).unwrap();

                loop {
                    let event = tokio::time::timeout(Duration::from_secs(4), events_rx.recv())
                        .await
                        .expect("runtime did not finish the boundary race")
                        .expect("runtime stopped during the boundary race");
                    let terminal = matches!(
                        &event,
                        RuntimeEvent::Finished { content } if content == "boundary inputs ordered"
                    );
                    events.push(event);
                    if terminal {
                        break;
                    }
                }

                let completion = events
                    .iter()
                    .position(|event| matches!(event, RuntimeEvent::ComputeCompleted { .. }))
                    .expect("missing compute completion event");
                let injected = events
                    .iter()
                    .position(|event| {
                        matches!(
                            event,
                            RuntimeEvent::QueuedMessagesInjected { contents }
                                if contents == &["boundary guide 1", "boundary guide 2"]
                        )
                    })
                    .expect("missing queued guidance event");
                let first_guidance = events
                    .iter()
                    .position(|event| {
                        matches!(
                            event,
                            RuntimeEvent::UserMessage { content } if content == "boundary guide 1"
                        )
                    })
                    .expect("missing first guidance event");
                let second_guidance = events
                    .iter()
                    .position(|event| {
                        matches!(
                            event,
                            RuntimeEvent::UserMessage { content } if content == "boundary guide 2"
                        )
                    })
                    .expect("missing second guidance event");
                assert!(completion < injected);
                assert!(injected < first_guidance);
                assert!(first_guidance < second_guidance);
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(event, RuntimeEvent::ComputeCompleted { .. }))
                        .count(),
                    1
                );
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(
                            event,
                            RuntimeEvent::UserMessage { content }
                                if content.starts_with("boundary guide ")
                        ))
                        .count(),
                    2
                );
                running.await.unwrap().unwrap();
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn detached_completion_during_stream_emits_ordered_response_boundaries() {
        let _runtime = isolate_top_level_runtime().await;
        tokio::task::LocalSet::new()
            .run_until(async {
                let cwd = tempfile::tempdir().unwrap();
                let (home, fixture_host, _) = child_test_host(cwd.path()).await;
                drop(fixture_host);
                let options = runtime_test_options(&home, cwd.path());
                let (events_tx, mut events_rx) = mpsc::unbounded_channel();
                let (_steering_tx, steering_rx) = mpsc::unbounded_channel();
                let cancellation = CancellationToken::new();
                let run_cancellation = cancellation.clone();
                let running = tokio::task::spawn_local(async move {
                    run(
                        options,
                        vec!["runtime-detached-stream-boundary".into()],
                        &events_tx,
                        steering_rx,
                        &run_cancellation,
                    )
                    .await
                });
                let mut events = Vec::new();

                loop {
                    let event = tokio::time::timeout(Duration::from_secs(4), events_rx.recv())
                        .await
                        .expect("runtime did not finish the streamed boundary race")
                        .expect("runtime stopped during the streamed boundary race");
                    let terminal = matches!(
                        &event,
                        RuntimeEvent::Finished { content }
                            if content == "streamed completion handled"
                    );
                    events.push(event);
                    if terminal {
                        break;
                    }
                }

                let boundaries = events
                    .iter()
                    .enumerate()
                    .filter_map(|(index, event)| match event {
                        RuntimeEvent::Finished { content } => Some((index, content.as_str())),
                        _ => None,
                    })
                    .collect::<Vec<_>>();
                assert_eq!(
                    boundaries
                        .iter()
                        .map(|(_, content)| *content)
                        .collect::<Vec<_>>(),
                    ["streamed detached boundary", "streamed completion handled"]
                );
                let streamed = events
                    .iter()
                    .position(|event| {
                        matches!(
                            event,
                            RuntimeEvent::ModelDelta { content }
                                if content == "streamed detached boundary"
                        )
                    })
                    .expect("missing streamed response content");
                let completion = events
                    .iter()
                    .position(|event| matches!(event, RuntimeEvent::ComputeCompleted { .. }))
                    .expect("missing detached completion classification");
                assert!(streamed < boundaries[0].0);
                assert!(boundaries[0].0 < completion);
                assert!(completion < boundaries[1].0);
                let resumed = events
                    .iter()
                    .enumerate()
                    .find_map(|(index, event)| {
                        (index > completion
                            && matches!(
                                event,
                                RuntimeEvent::ActivityChanged { activity }
                                    if activity == "working"
                            ))
                        .then_some(index)
                    })
                    .expect("missing working activity after detached completion");
                assert!(resumed < boundaries[1].0);
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(event, RuntimeEvent::ComputeDetached { .. }))
                        .count(),
                    1
                );
                assert_eq!(
                    events
                        .iter()
                        .filter(|event| matches!(event, RuntimeEvent::ComputeCompleted { .. }))
                        .count(),
                    1
                );
                let ready = events
                    .iter()
                    .enumerate()
                    .filter_map(|(index, event)| {
                        matches!(
                            event,
                            RuntimeEvent::ActivityChanged { activity } if activity == "ready"
                        )
                        .then_some(index)
                    })
                    .collect::<Vec<_>>();
                assert_eq!(ready.len(), 1);
                assert!(boundaries[0].0 < ready[0]);
                assert!(ready[0] < boundaries[1].0);
                running.await.unwrap().unwrap();
            })
            .await;
    }

    fn process_is_alive(pid: u32) -> bool {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|status| status.success())
    }

    #[tokio::test]
    async fn dropping_handle_cancels_infinite_javascript_and_closes_events() {
        let _runtime = isolate_top_level_runtime().await;
        let cwd = tempfile::tempdir().unwrap();
        let (home, fixture_host, _) = child_test_host(cwd.path()).await;
        drop(fixture_host);
        let handle = start(
            runtime_test_options(&home, cwd.path()),
            "drop-infinite".into(),
        );
        let events = take_events_and_drop(
            handle,
            |event| matches!(event, RuntimeEvent::ToolStarted { name, .. } if name == "compute"),
        )
        .await;
        await_runtime_channel_close(events).await;
    }

    #[tokio::test]
    async fn dropping_handle_kills_and_reaps_term_resistant_shell_tree() {
        let _runtime = isolate_top_level_runtime().await;
        let cwd = tempfile::tempdir().unwrap();
        let parent_pid = cwd.path().join("parent.pid");
        let child_pid = cwd.path().join("child.pid");
        let marker = cwd.path().join("late-marker");
        let command = format!(
            "trap '' TERM; echo $$ > {}; sh -c 'trap \"\" TERM; echo $$ > {}; sleep 1; touch {}; while :; do sleep 1; done' & wait",
            parent_pid.display(),
            child_pid.display(),
            marker.display(),
        );
        let (home, fixture_host, _) = child_test_host(cwd.path()).await;
        drop(fixture_host);
        let mut handle = start(
            runtime_test_options(&home, cwd.path()),
            format!("drop-exec:{command}"),
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if parent_pid.exists() && child_pid.exists() {
                    break;
                }
                tokio::select! {
                    event = handle.events.recv() => {
                        match event {
                            Some(RuntimeEvent::Error { message }) => {
                                panic!("runtime stopped before shell tree started: {message}");
                            }
                            Some(_) => {}
                            None => panic!("runtime stopped before shell tree started"),
                        }
                    }
                    _ = tokio::time::sleep(Duration::from_millis(10)) => {}
                }
            }
        })
        .await
        .expect("shell tree did not start");
        let parent = fs::read_to_string(&parent_pid)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        let child = fs::read_to_string(&child_pid)
            .unwrap()
            .trim()
            .parse::<u32>()
            .unwrap();
        let (_replacement_tx, replacement_rx) = mpsc::unbounded_channel();
        let events = std::mem::replace(&mut handle.events, replacement_rx);
        drop(handle);
        await_runtime_channel_close(events).await;
        assert!(
            !process_is_alive(parent),
            "shell leader survived Handle drop"
        );
        assert!(
            !process_is_alive(child),
            "shell descendant survived Handle drop"
        );
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert!(!marker.exists(), "cancelled shell descendant wrote marker");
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
            None,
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
            None,
        )
        .await
        .unwrap();
        assert_eq!(structured, json!({ "answer": "ok" }));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_profiles_override_atomically_without_leaking_to_siblings() {
        let cwd = tempfile::tempdir().unwrap();
        let (_state, host, registry) = child_test_host(cwd.path()).await;
        let inherited_cancellation = CancellationToken::new();
        let profiled_cancellation = CancellationToken::new();
        let inherited = run_child_agent(
            Arc::clone(&host),
            registry.clone(),
            cwd.path().to_owned(),
            "test-model".into(),
            "low".into(),
            "default".into(),
            json!({ "prompt": "settings" }),
            &inherited_cancellation,
            None,
            "parent",
            None,
        );
        let profiled = run_child_agent(
            Arc::clone(&host),
            registry.clone(),
            cwd.path().to_owned(),
            "test-model".into(),
            "low".into(),
            "default".into(),
            json!({ "prompt": "settings", "profile": "careful custom" }),
            &profiled_cancellation,
            None,
            "parent",
            None,
        );
        let (inherited, profiled) = tokio::join!(inherited, profiled);
        let inherited: Value = serde_json::from_str(inherited.unwrap().as_str().unwrap()).unwrap();
        let profiled: Value = serde_json::from_str(profiled.unwrap().as_str().unwrap()).unwrap();
        assert_eq!(
            inherited,
            json!({ "model": "test-model", "reasoning": "low", "serviceTier": "default" })
        );
        assert_eq!(
            profiled,
            json!({ "model": "profile-model", "reasoning": "high", "serviceTier": "fast" })
        );

        let error = run_child_agent(
            host,
            registry,
            cwd.path().to_owned(),
            "test-model".into(),
            "low".into(),
            "default".into(),
            json!({ "prompt": "settings", "profile": "missing" }),
            &CancellationToken::new(),
            None,
            "parent",
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(
            error,
            "[agent.invalid_profile] unknown agent profile: missing"
        );
    }

    #[test]
    fn agent_capability_lists_only_configured_profiles() {
        let inherited_only = agent_capability(&[]);
        assert_eq!(
            inherited_only.signature,
            "agent(prompt, { label?, output? })"
        );
        assert!(!inherited_only.description.contains("profile"));

        let profiles = vec![
            phi_js::AgentProfileSpec {
                name: "careful custom".into(),
                description: "Use stronger reasoning.".into(),
                model: "model".into(),
                reasoning: "high".into(),
                service_tier: "default".into(),
            },
            phi_js::AgentProfileSpec {
                name: "quick".into(),
                description: "Use for bounded work.".into(),
                model: "model".into(),
                reasoning: "low".into(),
                service_tier: "default".into(),
            },
        ];
        let configured = agent_capability(&profiles);
        assert_eq!(
            configured.signature,
            "agent(prompt, { label?, output?, profile? })"
        );
        assert!(
            configured
                .description
                .contains("Omit profile to inherit the current model settings")
        );
        assert!(configured.description.contains("\"careful custom\""));
        assert!(configured.description.contains("Use stronger reasoning."));
        assert!(
            configured.description.find("careful custom").unwrap()
                < configured.description.find("quick").unwrap()
        );
        let mut registry = Registry {
            protocol_version: phi_js::PROTOCOL_VERSION,
            default_model: "model".into(),
            default_reasoning: "low".into(),
            default_service_tier: "default".into(),
            instructions: Vec::new(),
            exposures: phi_js::RegistryExposures { direct_exec: false },
            capabilities: vec![configured],
            models: Vec::new(),
            agent_profiles: profiles,
        };
        let prompt = system_prompt(&registry);
        assert!(prompt.contains("agent(prompt, { label?, output?, profile? })"));
        registry.capabilities = vec![agent_capability(&[])];
        let inherited_prompt = system_prompt(&registry);
        assert!(inherited_prompt.contains("agent(prompt, { label?, output? })"));
        assert!(!inherited_prompt.contains("profile?"));
    }

    #[test]
    fn child_request_rejects_raw_overrides_and_invalid_profile_types() {
        for arguments in [
            json!({ "prompt": "test", "model": "other" }),
            json!({ "prompt": "test", "reasoning": "high" }),
            json!({ "prompt": "test", "serviceTier": "fast" }),
        ] {
            assert!(
                parse_child_request(arguments)
                    .unwrap_err()
                    .contains("unknown agent option")
            );
        }
        assert_eq!(
            parse_child_request(json!({ "prompt": "test", "profile": 1 })).unwrap_err(),
            "[agent.invalid_schema] profile must be a string"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_agents_share_compute_detach_poll_and_cancel_semantics() {
        let cwd = tempfile::tempdir().unwrap();
        let (_state, host, registry) = child_test_host(cwd.path()).await;
        let completed = run_test_child(
            Arc::clone(&host),
            registry.clone(),
            cwd.path(),
            "child-lifecycle",
            None,
        )
        .await
        .unwrap();
        let completed: Value = serde_json::from_str(completed.as_str().unwrap()).unwrap();
        assert_eq!(completed["status"], "completed");
        assert_eq!(completed["result"]["value"], "isolated");

        let cancelled = run_test_child(host, registry, cwd.path(), "child-cancel", None)
            .await
            .unwrap();
        let cancelled: Value = serde_json::from_str(cancelled.as_str().unwrap()).unwrap();
        assert_eq!(cancelled["status"], "cancelled");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn child_waits_for_detached_compute_and_continues_after_completion() {
        let cwd = tempfile::tempdir().unwrap();
        let (_state, host, registry) = child_test_host(cwd.path()).await;

        let result = run_test_child(
            host,
            registry,
            cwd.path(),
            "child-detached-completion",
            None,
        )
        .await
        .unwrap();

        assert_eq!(result, json!("detached completion handled"));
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
    async fn javascript_worker_polls_async_ops_on_the_isolate_thread() {
        let cwd = tempfile::tempdir().unwrap();
        let (_state, host, registry) = child_test_host(cwd.path()).await;
        let direct_exec = registry.exposures.direct_exec;
        let mut capabilities = registry.capabilities;
        capabilities.push(phi_js::CapabilitySpec {
            name: "agent.run".into(),
            signature: "agent(prompt, { label?, output? })".into(),
            description: "test".into(),
            returns: "test".into(),
            errors: "test".into(),
        });
        let result = spawn_isolated_worker(move |runtime| {
            let worker_thread = format!("{:?}", std::thread::current().id());
            let core_handler: phi_js::CoreCapabilityHandler =
                Arc::new(move |_name, _arguments, _emit, _cancellation| {
                    Box::pin(async move { Ok(json!(format!("{:?}", std::thread::current().id()))) })
                });
            let cancellation = CancellationToken::new();
            let result = runtime.block_on(phi_js::execute_with_dispatcher(
                host,
                phi_js::ExecutionCapabilities {
                    specs: &capabilities,
                    direct_exec,
                },
                HashMap::new(),
                r#"return await agent("report the operation-driver thread");"#,
                &cancellation,
                None,
                Some(core_handler),
            ))?;
            anyhow::ensure!(
                result == json!(worker_thread),
                "async operation ran on {result}, not isolate thread {worker_thread}"
            );
            Ok(())
        })
        .await
        .unwrap();
        result.unwrap();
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
            None,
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
            exposures: phi_js::RegistryExposures { direct_exec: false },
            capabilities: vec![phi_js::CapabilitySpec {
                name: "example.lookup".into(),
                signature: "example.lookup({ id })".into(),
                description: "Look up one record.".into(),
                returns: "{ id, value }.".into(),
                errors: "Fails when absent.".into(),
            }],
            models: Vec::new(),
            agent_profiles: Vec::new(),
        };
        let prompt = system_prompt(&registry);
        for expected in [
            "example.lookup({ id })",
            "Look up one record.",
            "{ id, value }.",
            "Fails when absent.",
            "Promise.all",
            "JSON-compatible",
            "model inference for uncertainty and judgment",
            "resolved uncertainty into explicit criteria",
            "deterministically implied continuation",
            "authorized action, verification, and raw intermediates",
            "semantic judgment, ambiguity, unexpected results, or safety boundaries",
            "ask the operator when authorization or unresolved intent requires it",
            "never shell syntax",
            "saved compute scripts",
            "await exec",
            "ISO 24495-1",
            "ASD-STE100",
            "WCAG/COGA",
            "Be concise by default",
            "Lead with the answer or next action",
            "Match detail to the request",
            "every sentence serves the user's goal",
            "Return only the revised response",
            "Keep working until",
            "progress as commentary",
            "no useful independent work remains",
            "Do not call `compute_poll` merely to wait, repeatedly, or on a timer",
            "`compute.completed` notification",
            "default terminal poll",
            "use it directly instead of polling",
            "not the final answer to the user",
            "Do not launch another agent harness",
            "Use the test instructions.",
        ] {
            assert!(prompt.contains(expected), "missing {expected}");
        }
    }

    #[test]
    fn initialization_migrates_earlier_defaults_without_overwriting_custom_configs() {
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

        let legacy = tempfile::tempdir().unwrap();
        let legacy_home = phi_core::home::PhiHome {
            root: legacy.path().to_owned(),
        };
        fs::create_dir_all(&legacy_home.root).unwrap();
        fs::write(legacy_home.config(), LEGACY_DEFAULT_CONFIG).unwrap();
        initialize_at(&legacy_home).unwrap();
        assert_eq!(
            fs::read_to_string(legacy_home.config()).unwrap(),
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
    fn provider_tool_surface_is_compute_lifecycle_only() {
        let source = include_str!("../../../plugins/openai/plugin.js");
        assert!(source.contains("tools: computeTools()"));
        for name in ["compute", "compute_poll", "compute_cancel"] {
            assert!(source.contains(&format!("name: \"{name}\"")));
        }
        assert!(!source.contains("name: \"execute\""));
        assert!(source.contains("direct exec({command, stdin?})"));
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
    fn compute_output_limit_returns_a_small_structured_error() {
        let capabilities = vec!["search.files".into(), "phi.session".into()];
        let (result, text) =
            limit_compute_output(json!("x".repeat(MAX_COMPUTE_OUTPUT_BYTES)), &capabilities)
                .unwrap();
        assert_eq!(result["error"]["code"], "compute_output_too_large");
        assert_eq!(result["error"]["limitBytes"], MAX_COMPUTE_OUTPUT_BYTES);
        assert!(result["error"]["actualBytes"].as_u64().unwrap() > MAX_COMPUTE_OUTPUT_BYTES as u64);
        assert_eq!(result["error"]["capabilities"], json!(capabilities));
        assert!(text.len() < MAX_COMPUTE_OUTPUT_BYTES);
        assert!(!text.contains(&"x".repeat(1_000)));
    }

    #[test]
    fn compute_output_limit_preserves_results_within_the_limit() {
        let expected = json!({ "value": "small" });
        let (result, text) = limit_compute_output(expected.clone(), &[]).unwrap();
        assert_eq!(result, expected);
        assert_eq!(text, serde_json::to_string(&expected).unwrap());
    }

    fn test_capability() -> CapabilityInvocation {
        CapabilityInvocation {
            id: "cap-test".into(),
            name: "process.exec".into(),
            label: "process.exec".into(),
            started: Instant::now(),
            duration_ms: None,
            status: "running",
            output: VecDeque::new(),
            output_bytes: 0,
            overwritten: false,
        }
    }

    #[test]
    fn capability_output_rolls_at_64_kib_across_both_channels() {
        let mut capability = test_capability();
        push_capability_output(&mut capability, "stdout", &"a".repeat(40 * 1024));
        push_capability_output(&mut capability, "stderr", &"b".repeat(40 * 1024));
        assert_eq!(capability.output_bytes, MAX_CAPABILITY_OUTPUT_BYTES);
        assert!(capability.overwritten);
        assert_eq!(
            capability
                .output
                .iter()
                .map(|chunk| chunk.data.len())
                .sum::<usize>(),
            MAX_CAPABILITY_OUTPUT_BYTES
        );
        assert_eq!(capability.output.front().unwrap().data.len(), 24 * 1024);
    }

    #[tokio::test]
    async fn capability_tail_is_utf8_safe_and_reports_both_loss_modes() {
        let mut capability = test_capability();
        push_capability_output(&mut capability, "stdout", "old🙂new");
        capability.overwritten = true;
        let job = ComputeJob {
            id: "compute-test".into(),
            execution_id: "tool-test".into(),
            started: Instant::now(),
            cancellation: CancellationToken::new(),
            state: Mutex::new(ComputeJobState {
                status: ComputeStatus::Running,
                duration_ms: None,
                result: None,
                error: None,
                capabilities: vec![capability],
            }),
            changed: Notify::new(),
        };
        let value = job_snapshot(&job, Some(("cap-test".into(), 6, 6))).await;
        assert_eq!(value["output"]["stdout"], "new");
        assert_eq!(value["output"]["selectedBytes"], 3);
        assert_eq!(value["output"]["overwritten"], true);
        assert_eq!(value["output"]["omitted"], true);

        let requested = MAX_REQUESTED_CAPABILITY_OUTPUT_BYTES as u64 + 1;
        let value = job_snapshot(
            &job,
            Some((
                "cap-test".into(),
                requested,
                MAX_REQUESTED_CAPABILITY_OUTPUT_BYTES,
            )),
        )
        .await;
        assert_eq!(value["output"]["requestedBytes"], requested);
        assert_eq!(value["output"]["requestCapped"], true);
    }

    #[tokio::test]
    async fn escape_heavy_capability_tail_fits_the_serialized_poll_envelope() {
        let mut capability = test_capability();
        for index in 0..16 {
            let (channel, unit) = if index % 2 == 0 {
                ("stdout", "\u{0001}\"")
            } else {
                ("stderr", "\n\\")
            };
            push_capability_output(&mut capability, channel, &unit.repeat(2_048));
        }
        assert_eq!(capability.output_bytes, MAX_CAPABILITY_OUTPUT_BYTES);

        let job = ComputeJob {
            id: "compute-escape-heavy".into(),
            execution_id: "tool-escape-heavy".into(),
            started: Instant::now(),
            cancellation: CancellationToken::new(),
            state: Mutex::new(ComputeJobState {
                status: ComputeStatus::Running,
                duration_ms: None,
                result: None,
                error: None,
                capabilities: vec![capability],
            }),
            changed: Notify::new(),
        };

        let snapshot = job_snapshot(
            &job,
            Some((
                "cap-test".into(),
                MAX_REQUESTED_CAPABILITY_OUTPUT_BYTES as u64,
                MAX_REQUESTED_CAPABILITY_OUTPUT_BYTES,
            )),
        )
        .await;
        let serialized = serde_json::to_vec(&snapshot).unwrap();
        assert_eq!(snapshot["jobId"], "compute-escape-heavy");
        assert_eq!(snapshot["status"], "running");
        assert!(snapshot.get("output").is_some());
        assert!(
            snapshot["output"]["stdout"]
                .as_str()
                .unwrap()
                .contains('\u{0001}')
        );
        assert!(snapshot["output"]["stdout"].as_str().unwrap().contains('"'));
        assert!(
            snapshot["output"]["stderr"]
                .as_str()
                .unwrap()
                .contains('\n')
        );
        assert!(
            snapshot["output"]["stderr"]
                .as_str()
                .unwrap()
                .contains('\\')
        );
        assert!(snapshot["output"]["selectedBytes"].as_u64().unwrap() < 64 * 1024);
        assert_eq!(snapshot["output"]["omitted"], true);
        assert_eq!(snapshot["output"]["requestCapped"], true);
        assert!(serialized.len() > MAX_COMPUTE_OUTPUT_BYTES - 32);
        assert!(serialized.len() <= MAX_COMPUTE_OUTPUT_BYTES);
    }

    #[test]
    fn poll_options_reject_zero_bytes_and_cap_large_requests() {
        assert!(
            parse_output_request(Some(&json!({
                "capabilityId": "cap", "bytes": 0
            })))
            .is_err()
        );
        let requested = MAX_REQUESTED_CAPABILITY_OUTPUT_BYTES as u64 + 1;
        let parsed = parse_output_request(Some(&json!({
            "capabilityId": "cap", "bytes": requested
        })))
        .unwrap()
        .unwrap();
        assert_eq!(parsed.1, requested);
        assert_eq!(parsed.2, MAX_REQUESTED_CAPABILITY_OUTPUT_BYTES);
    }

    #[test]
    fn poll_wait_is_bounded_at_thirty_seconds() {
        assert_eq!(parse_poll_wait(None).unwrap(), 0);
        assert_eq!(
            parse_poll_wait(Some(&json!(MAX_POLL_WAIT_MS))).unwrap(),
            MAX_POLL_WAIT_MS
        );
        assert!(parse_poll_wait(Some(&json!(MAX_POLL_WAIT_MS + 1))).is_err());
    }

    #[tokio::test]
    async fn compute_source_resolution_validates_forms_and_snapshots_files() {
        let cwd = tempfile::tempdir().unwrap();
        let cancellation = CancellationToken::new();
        let relative = cwd.path().join("saved.js");
        fs::write(&relative, "return {version: 1, input};").unwrap();
        let arguments = json!({ "path": "saved.js", "input": null });
        let source =
            resolve_compute_source(arguments.as_object().unwrap(), cwd.path(), &cancellation)
                .await
                .unwrap();
        assert_eq!(source.code, "return {version: 1, input};");
        assert_eq!(source.input, Some(Value::Null));
        assert_eq!(
            PathBuf::from(&source.name),
            relative.canonicalize().unwrap()
        );
        fs::write(&relative, "return {version: 2};").unwrap();
        assert_eq!(source.code, "return {version: 1, input};");

        let absolute_arguments = json!({ "path": relative.canonicalize().unwrap() });
        let absolute = resolve_compute_source(
            absolute_arguments.as_object().unwrap(),
            cwd.path(),
            &cancellation,
        )
        .await
        .unwrap();
        assert_eq!(absolute.code, "return {version: 2};");
        assert_eq!(absolute.input, None);

        for arguments in [
            json!({}),
            json!({ "code": "return 1", "path": "saved.js" }),
            json!({ "code": 1 }),
            json!({ "path": "" }),
        ] {
            assert!(
                resolve_compute_source(arguments.as_object().unwrap(), cwd.path(), &cancellation,)
                    .await
                    .is_err()
            );
        }
        assert!(
            resolve_compute_source(
                json!({ "path": "." }).as_object().unwrap(),
                cwd.path(),
                &cancellation,
            )
            .await
            .unwrap_err()
            .contains("not a regular file")
        );
        #[cfg(unix)]
        {
            let fifo = cwd.path().join("pipe.js");
            assert!(
                std::process::Command::new("mkfifo")
                    .arg(&fifo)
                    .status()
                    .unwrap()
                    .success()
            );
            let error = tokio::time::timeout(
                Duration::from_secs(1),
                resolve_compute_source(
                    json!({ "path": "pipe.js" }).as_object().unwrap(),
                    cwd.path(),
                    &cancellation,
                ),
            )
            .await
            .expect("FIFO validation blocked")
            .unwrap_err();
            assert!(error.contains("not a regular file"), "{error}");
        }
        let invalid = cwd.path().join("invalid.js");
        fs::write(&invalid, [0xff, 0xfe]).unwrap();
        assert!(
            resolve_compute_source(
                json!({ "path": "invalid.js" }).as_object().unwrap(),
                cwd.path(),
                &cancellation,
            )
            .await
            .unwrap_err()
            .contains("not valid UTF-8")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let unreadable = cwd.path().join("unreadable.js");
            fs::write(&unreadable, "return 1;").unwrap();
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
            let error = resolve_compute_source(
                json!({ "path": "unreadable.js" }).as_object().unwrap(),
                cwd.path(),
                &cancellation,
            )
            .await
            .unwrap_err();
            fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o600)).unwrap();
            assert!(error.contains("cannot read compute script"), "{error}");
        }
        assert!(
            resolve_compute_source(
                json!({ "path": "missing.js" }).as_object().unwrap(),
                cwd.path(),
                &cancellation,
            )
            .await
            .unwrap_err()
            .contains("cannot resolve compute script")
        );
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        assert_eq!(
            resolve_compute_source(
                json!({ "path": "saved.js" }).as_object().unwrap(),
                cwd.path(),
                &cancelled,
            )
            .await
            .unwrap_err(),
            "compute script loading was cancelled"
        );
        let large = cwd.path().join("large.js");
        fs::File::create(&large)
            .unwrap()
            .set_len(256 * 1024 * 1024)
            .unwrap();
        let during_read = CancellationToken::new();
        let cancel = during_read.clone();
        let large_arguments = json!({ "path": "large.js" });
        let loading = resolve_compute_source(
            large_arguments.as_object().unwrap(),
            cwd.path(),
            &during_read,
        );
        let cancelling = async move {
            tokio::time::sleep(Duration::from_millis(1)).await;
            cancel.cancel();
        };
        let (result, ()) = tokio::join!(loading, cancelling);
        assert_eq!(result.unwrap_err(), "compute script loading was cancelled");
    }

    #[test]
    fn retained_result_limit_accepts_below_and_at_but_rejects_above() {
        let limit = 1024;
        for (bytes, accepted) in [(limit - 1, true), (limit, true), (limit + 1, false)] {
            let value = json!("x".repeat(bytes - 2));
            let (result, text) = limit_compute_output_to(value.clone(), limit).unwrap();
            assert!(text.len() <= limit);
            if accepted {
                assert_eq!(result, value);
            } else {
                assert_eq!(result["error"]["code"], "compute_output_too_large");
            }
        }
    }

    #[tokio::test]
    async fn targeted_output_omits_near_limit_result_and_unrelated_invocations() {
        let mut selected = test_capability();
        selected.id = "cap-selected".into();
        push_capability_output(&mut selected, "stdout", &"o".repeat(60 * 1024));
        let mut capabilities = (0..8)
            .map(|index| CapabilityInvocation {
                id: format!("cap-unrelated-{index}"),
                name: "fixture.unrelated".into(),
                label: format!("fixture.unrelated {index}"),
                started: Instant::now(),
                duration_ms: Some(1),
                status: "completed",
                output: VecDeque::new(),
                output_bytes: 0,
                overwritten: false,
            })
            .collect::<Vec<_>>();
        capabilities.insert(3, selected);
        let job = ComputeJob {
            id: "compute-targeted".into(),
            execution_id: "tool-targeted".into(),
            started: Instant::now(),
            cancellation: CancellationToken::new(),
            state: Mutex::new(ComputeJobState {
                status: ComputeStatus::Completed,
                duration_ms: Some(1),
                result: Some(json!("r".repeat(60 * 1024))),
                error: None,
                capabilities,
            }),
            changed: Notify::new(),
        };

        let snapshot = job_snapshot(
            &job,
            Some((
                "cap-selected".into(),
                MAX_REQUESTED_CAPABILITY_OUTPUT_BYTES as u64,
                MAX_REQUESTED_CAPABILITY_OUTPUT_BYTES,
            )),
        )
        .await;

        assert_eq!(snapshot["jobId"], "compute-targeted");
        assert_eq!(snapshot["status"], "completed");
        assert_eq!(snapshot["capability"]["id"], "cap-selected");
        assert!(snapshot.get("result").is_none());
        assert!(snapshot.get("capabilities").is_none());
        assert!(snapshot.get("capabilityCounts").is_none());
        assert!(snapshot["output"]["selectedBytes"].as_u64().unwrap() >= 60 * 1024);
        assert!(serde_json::to_vec(&snapshot).unwrap().len() <= MAX_COMPUTE_OUTPUT_BYTES);
    }

    #[tokio::test]
    async fn terminal_poll_envelope_and_active_metadata_are_hard_bounded() {
        let capabilities = (0..100)
            .map(|index| CapabilityInvocation {
                id: format!("cap-{index}"),
                name: "fixture.read".into(),
                label: format!("fixture.read {index}"),
                started: Instant::now(),
                duration_ms: None,
                status: "running",
                output: VecDeque::new(),
                output_bytes: 0,
                overwritten: false,
            })
            .collect();
        let job = ComputeJob {
            id: "compute-many".into(),
            execution_id: "tool-many".into(),
            started: Instant::now(),
            cancellation: CancellationToken::new(),
            state: Mutex::new(ComputeJobState {
                status: ComputeStatus::Completed,
                duration_ms: Some(1),
                result: None,
                error: None,
                capabilities,
            }),
            changed: Notify::new(),
        };
        {
            let mut state = job.state.lock().await;
            let limit = poll_result_limit(&base_job_snapshot(&job, &state));
            state.result = Some(
                limit_compute_output_to(json!("x".repeat(MAX_COMPUTE_OUTPUT_BYTES - 2)), limit)
                    .unwrap()
                    .0,
            );
        }
        let snapshot = job_snapshot(&job, None).await;
        assert_eq!(
            snapshot["capabilities"].as_array().unwrap().len(),
            MAX_VISIBLE_CAPABILITIES
        );
        assert_eq!(snapshot["capabilityCounts"]["total"], 100);
        assert_eq!(snapshot["capabilityCounts"]["running"], 100);
        assert_eq!(snapshot["capabilitiesOmitted"], 36);
        assert_eq!(
            snapshot["result"]["error"]["code"],
            "compute_output_too_large"
        );
        assert!(serde_json::to_vec(&snapshot).unwrap().len() <= MAX_COMPUTE_OUTPUT_BYTES);
    }

    #[tokio::test]
    async fn long_multibyte_metadata_keeps_all_snapshot_phases_under_the_byte_limit() {
        let mut capabilities = (0..100)
            .map(|index| CapabilityInvocation {
                id: format!("cap-{index}"),
                name: "能力".repeat(2_048),
                label: "🙂実行".repeat(2_048),
                started: Instant::now(),
                duration_ms: None,
                status: "running",
                output: VecDeque::new(),
                output_bytes: 0,
                overwritten: false,
            })
            .collect::<Vec<_>>();
        push_capability_output(&mut capabilities[99], "stdout", "targeted🙂output");
        let job = ComputeJob {
            id: "compute-long-metadata".into(),
            execution_id: "tool-long-metadata".into(),
            started: Instant::now(),
            cancellation: CancellationToken::new(),
            state: Mutex::new(ComputeJobState {
                status: ComputeStatus::Running,
                duration_ms: None,
                result: None,
                error: None,
                capabilities,
            }),
            changed: Notify::new(),
        };

        let immediate = job_snapshot(&job, None).await;
        assert_snapshot_metadata_is_bounded(&immediate, "running", 100, 100, 36);

        let targeted = job_snapshot(&job, Some(("cap-99".into(), 4096, 4096))).await;
        assert_eq!(targeted["jobId"], "compute-long-metadata");
        assert_eq!(targeted["status"], "running");
        assert_eq!(targeted["capability"]["id"], "cap-99");
        assert!(
            targeted["capability"]["name"].as_str().unwrap().len() <= MAX_CAPABILITY_METADATA_BYTES
        );
        assert!(
            targeted["capability"]["label"].as_str().unwrap().len()
                <= MAX_CAPABILITY_METADATA_BYTES
        );
        assert!(targeted.get("capabilities").is_none());
        assert!(targeted.get("capabilityCounts").is_none());
        assert_eq!(targeted["output"]["stdout"], "targeted🙂output");
        assert!(serde_json::to_vec(&targeted).unwrap().len() <= MAX_COMPUTE_OUTPUT_BYTES);

        {
            let mut state = job.state.lock().await;
            state.status = ComputeStatus::Completed;
            state.duration_ms = Some(elapsed_ms(job.started));
            state.result = Some(json!({ "ok": true }));
            for capability in &mut state.capabilities {
                capability.status = "completed";
                capability.duration_ms = Some(elapsed_ms(capability.started));
            }
        }
        let terminal = job_snapshot(&job, None).await;
        assert_snapshot_metadata_is_bounded(&terminal, "completed", 100, 0, 36);
        assert_eq!(terminal["jobId"], "compute-long-metadata");
        assert_eq!(terminal["result"]["ok"], true);
    }

    fn assert_snapshot_metadata_is_bounded(
        snapshot: &Value,
        status: &str,
        total: u64,
        running: u64,
        omitted: u64,
    ) {
        assert_eq!(snapshot["status"], status);
        assert_eq!(snapshot["capabilityCounts"]["total"], total);
        assert_eq!(snapshot["capabilityCounts"]["running"], running);
        assert_eq!(snapshot["capabilitiesOmitted"], omitted);
        let capabilities = snapshot["capabilities"].as_array().unwrap();
        assert_eq!(capabilities.len(), MAX_VISIBLE_CAPABILITIES);
        for capability in capabilities {
            assert!(capability["name"].as_str().unwrap().len() <= MAX_CAPABILITY_METADATA_BYTES);
            assert!(capability["label"].as_str().unwrap().len() <= MAX_CAPABILITY_METADATA_BYTES);
        }
        assert!(serde_json::to_vec(snapshot).unwrap().len() <= MAX_COMPUTE_OUTPUT_BYTES);
    }

    #[test]
    fn queued_compute_can_be_cancelled_while_blocking_pool_is_saturated() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        tokio::task::LocalSet::new().block_on(&runtime, async {
            let cwd = tempfile::tempdir().unwrap();
            let (home, host, registry) = child_test_host(cwd.path()).await;
            let options = RunOptions {
                workspace: cwd.path().to_owned(),
                config_path: home.path().join("config.js"),
                session_id: None,
                output_schema: None,
                observability: None,
            };
            let state = SessionState {
                messages: Vec::new(),
                model: "test-model".into(),
                reasoning: "low".into(),
                service_tier: "default".into(),
                compactions: 0,
            };
            let jobs = Arc::new(Mutex::new(HashMap::new()));
            let (done, _done_rx) = mpsc::unbounded_channel();
            let (events, _events_rx) = mpsc::unbounded_channel();
            let cancellation = CancellationToken::new();
            let (started_tx, started_rx) = tokio::sync::oneshot::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let blocker = tokio::task::spawn_blocking(move || {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
            });
            started_rx.await.unwrap();

            let detached = handle_compute_tool(
                "compute",
                json!({ "code": "while (true) {}", "detachAfterMs": 0 }),
                Arc::clone(&host),
                &registry,
                &options,
                &state,
                "session-saturated",
                "tool-saturated",
                &cancellation,
                Arc::clone(&jobs),
                done.clone(),
                events.clone(),
            )
            .await;
            let job_id = detached["jobId"].as_str().unwrap().to_owned();
            tokio::task::yield_now().await;

            let cancelled = tokio::time::timeout(
                Duration::from_secs(1),
                handle_compute_tool(
                    "compute_cancel",
                    json!({ "jobId": job_id }),
                    host,
                    &registry,
                    &options,
                    &state,
                    "session-saturated",
                    "tool-saturated",
                    &cancellation,
                    jobs,
                    done,
                    events,
                ),
            )
            .await;
            let _ = release_tx.send(());
            blocker.await.unwrap();

            assert_eq!(
                cancelled.expect("queued cancellation timed out")["status"],
                "cancelled"
            );
        });
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compute_detaches_polls_and_cancels_with_session_scoped_jobs() {
        tokio::task::LocalSet::new().run_until(async {
            let cwd = tempfile::tempdir().unwrap();
            let (home, host, mut registry) = child_test_host(cwd.path()).await;
            let agent = agent_capability(&registry.agent_profiles);
            registry.capabilities.push(agent);
            let options = RunOptions {
                workspace: cwd.path().to_owned(),
                config_path: home.path().join("config.js"),
                session_id: None,
                output_schema: None,
                observability: None,
            };
            let state = SessionState {
                messages: Vec::new(), model: "test-model".into(), reasoning: "low".into(),
                service_tier: "default".into(), compactions: 0,
            };
            let jobs = Arc::new(Mutex::new(HashMap::new()));
            let (done, _done_rx) = mpsc::unbounded_channel();
            let (events, _events_rx) = mpsc::unbounded_channel();
            let cancellation = CancellationToken::new();
            let detached = handle_compute_tool(
                "compute", json!({ "code": "return await fixture.read();", "detachAfterMs": 0 }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-a", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(detached["status"], "running");
            let job_id = detached["jobId"].as_str().unwrap();
            let terminal = handle_compute_tool(
                "compute_poll", json!({ "jobId": job_id, "waitMs": 1000 }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-a", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(terminal["status"], "completed");
            assert_eq!(terminal["result"]["value"], "isolated");

            let reusable = cwd.path().join("reusable.js");
            fs::write(
                &reusable,
                r#"
const child = JSON.parse(await agent("settings", { profile: "careful custom" }));
const capability = await fixture.read();
const directory = (await exec({ command: "pwd" })).stdout.trim();
return { input, child, capability, directory };
"#,
            )
            .unwrap();
            let saved = handle_compute_tool(
                "compute", json!({
                    "path": "reusable.js",
                    "input": { "target": "relative" }
                }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-saved", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(saved["input"]["target"], "relative", "saved={saved}");
            assert_eq!(saved["capability"]["value"], "isolated");
            assert_eq!(
                saved["directory"],
                cwd.path().canonicalize().unwrap().display().to_string()
            );
            assert_eq!(saved["child"]["model"], "profile-model");
            assert_eq!(saved["child"]["reasoning"], "high");
            let absolute = handle_compute_tool(
                "compute", json!({
                    "path": reusable.canonicalize().unwrap(),
                    "input": "absolute"
                }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-absolute", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(absolute["input"], "absolute");
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&reusable, cwd.path().join("reusable-link.js"))
                    .unwrap();
                let symlinked = handle_compute_tool(
                    "compute", json!({
                        "path": "reusable-link.js", "input": "symlink"
                    }),
                    Arc::clone(&host), &registry, &options, &state, "session-a", "tool-symlink", &cancellation,
                    Arc::clone(&jobs), done.clone(), events.clone(),
                ).await;
                assert_eq!(symlinked["input"], "symlink");
                assert_eq!(symlinked["capability"]["value"], "isolated");
            }

            let snapshot_script = cwd.path().join("snapshot.js");
            fs::write(
                &snapshot_script,
                "await fixture.read({delayMs: 100}); return {version: 1, input};",
            )
            .unwrap();
            let snapshot = handle_compute_tool(
                "compute", json!({
                    "path": "snapshot.js", "input": [1, 2], "detachAfterMs": 0
                }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-snapshot", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(snapshot["status"], "running");
            fs::write(&snapshot_script, "return {version: 2};").unwrap();
            let snapshot_terminal = handle_compute_tool(
                "compute_poll", json!({ "jobId": snapshot["jobId"], "waitMs": 1000 }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-snapshot-poll", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(snapshot_terminal["result"]["version"], 1);
            assert_eq!(snapshot_terminal["result"]["input"], json!([1, 2]));

            let broken_script = cwd.path().join("broken.js");
            fs::write(&broken_script, "const broken = ;").unwrap();
            let broken = handle_compute_tool(
                "compute", json!({ "path": "broken.js" }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-broken", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(broken["error"]["code"], "compute_failed");
            assert!(
                broken["error"]["message"]
                    .as_str()
                    .unwrap()
                    .contains(broken_script.canonicalize().unwrap().to_str().unwrap())
            );
            #[cfg(unix)]
            {
                std::os::unix::fs::symlink(&broken_script, cwd.path().join("broken-link.js"))
                    .unwrap();
                let broken_link = handle_compute_tool(
                    "compute", json!({ "path": "broken-link.js" }),
                    Arc::clone(&host), &registry, &options, &state, "session-a", "tool-broken-link", &cancellation,
                    Arc::clone(&jobs), done.clone(), events.clone(),
                ).await;
                assert_eq!(broken_link["error"]["code"], "compute_failed");
                let message = broken_link["error"]["message"].as_str().unwrap();
                assert!(message.contains(broken_script.canonicalize().unwrap().to_str().unwrap()));
                assert!(!message.contains("broken-link.js"));
            }

            let before_threshold = handle_compute_tool(
                "compute", json!({ "code": "return await fixture.read();", "detachAfterMs": 1000 }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-fast", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(before_threshold["value"], "isolated");

            let inspected = handle_compute_tool(
                "compute", json!({ "code": "return await fixture.read();", "inspect": true }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-inspected", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(inspected["status"], "completed");
            assert_eq!(inspected["result"]["value"], "isolated");
            let inspected_job_id = inspected["jobId"].as_str().unwrap();
            let inspected_capability_id = inspected["capabilities"][0]["id"].as_str().unwrap();
            let inspected_output = handle_compute_tool(
                "compute_poll", json!({
                    "jobId": inspected_job_id,
                    "output": { "capabilityId": inspected_capability_id, "bytes": 1 }
                }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-inspected-poll", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(inspected_output["output"]["capabilityId"], inspected_capability_id);
            assert!(inspected_output["output"]["selectedBytes"].as_u64().unwrap() <= 1);

            let invalid_inspect = handle_compute_tool(
                "compute", json!({ "code": "return 1;", "inspect": "true" }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-invalid-inspect", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(invalid_inspect["error"]["code"], "invalid_arguments");

            let inspected_failure = handle_compute_tool(
                "compute", json!({ "code": "throw new Error(\"failure\");", "inspect": true }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-inspected-failure", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(inspected_failure["status"], "failed");
            assert!(inspected_failure["jobId"].is_string());
            assert!(inspected_failure["error"].is_string());

            let delayed = handle_compute_tool(
                "compute", json!({ "code": "return await fixture.read({delayMs: 100});", "detachAfterMs": 10 }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-delayed", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(delayed["status"], "running");
            let capability_id = delayed["capabilities"][0]["id"].as_str().unwrap();
            let live = handle_compute_tool(
                "compute_poll", json!({
                    "jobId": delayed["jobId"],
                    "output": { "capabilityId": capability_id }
                }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-poll", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(live["output"]["stdout"], "started🙂");
            assert!(live["output"].get("stderr").is_some());
            let delayed_terminal = handle_compute_tool(
                "compute_poll", json!({ "jobId": delayed["jobId"], "waitMs": 1000 }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-poll", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(delayed_terminal["status"], "completed");
            let terminal_duration = delayed_terminal["durationMs"].as_u64().unwrap();
            tokio::time::sleep(Duration::from_millis(25)).await;
            let repeated_terminal = handle_compute_tool(
                "compute_poll", json!({ "jobId": delayed["jobId"] }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-poll", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            assert_eq!(repeated_terminal["status"], "completed");
            assert_eq!(repeated_terminal["durationMs"], terminal_duration);

            let running = handle_compute_tool(
                "compute", json!({ "code": "while (true) {}", "detachAfterMs": 0 }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-a", &cancellation,
                Arc::clone(&jobs), done.clone(), events.clone(),
            ).await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            let cancelled = handle_compute_tool(
                "compute_cancel", json!({ "jobId": running["jobId"] }),
                Arc::clone(&host), &registry, &options, &state, "session-a", "tool-a", &cancellation,
                Arc::clone(&jobs), done, events,
            ).await;
            assert_eq!(cancelled["status"], "cancelled");

            let other_session_jobs = Arc::new(Mutex::new(HashMap::new()));
            let hidden = handle_compute_tool(
                "compute_poll", json!({ "jobId": job_id }),
                host, &registry, &options, &state, "session-b", "tool-b", &cancellation,
                other_session_jobs, mpsc::unbounded_channel().0, mpsc::unbounded_channel().0,
            ).await;
            assert_eq!(hidden["error"]["code"], "job_not_found");
        }).await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compute_terminal_status_waits_for_unawaited_exec_cleanup() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for fails in [false, true] {
                    let cwd = tempfile::tempdir().unwrap();
                    let marker = cwd.path().join("late.txt");
                    let (home, host, registry) = child_test_host(cwd.path()).await;
                    let options = RunOptions {
                        workspace: cwd.path().to_owned(),
                        config_path: home.path().join("config.js"),
                        session_id: None,
                        output_schema: None,
                        observability: None,
                    };
                    let state = SessionState {
                        messages: Vec::new(),
                        model: "test-model".into(),
                        reasoning: "low".into(),
                        service_tier: "default".into(),
                        compactions: 0,
                    };
                    let jobs = Arc::new(Mutex::new(HashMap::new()));
                    let (done, _done_rx) = mpsc::unbounded_channel();
                    let (events, mut events_rx) = mpsc::unbounded_channel();
                    let cancellation = CancellationToken::new();
                    let command = format!(
                        "sh -c 'trap \"sleep 1; touch {}; exit\" TERM; sleep 1; touch {}' & wait",
                        marker.display(),
                        marker.display()
                    );
                    let terminal = if fails {
                        "throw new Error('boom');"
                    } else {
                        "return 'done';"
                    };
                    let code = format!(
                        "exec({{command: {}}}); {terminal}",
                        serde_json::to_string(&command).unwrap()
                    );
                    let started = Instant::now();
                    let detached = handle_compute_tool(
                        "compute",
                        json!({ "code": code, "detachAfterMs": 0 }),
                        Arc::clone(&host),
                        &registry,
                        &options,
                        &state,
                        "session-cleanup",
                        "tool-cleanup",
                        &cancellation,
                        Arc::clone(&jobs),
                        done.clone(),
                        events.clone(),
                    )
                    .await;
                    assert_eq!(detached["status"], "running");
                    let terminal = handle_compute_tool(
                        "compute_poll",
                        json!({ "jobId": detached["jobId"], "waitMs": 3000 }),
                        host,
                        &registry,
                        &options,
                        &state,
                        "session-cleanup",
                        "tool-cleanup",
                        &cancellation,
                        jobs,
                        done,
                        events,
                    )
                    .await;
                    assert_eq!(
                        terminal["status"],
                        if fails { "failed" } else { "completed" }
                    );
                    assert_ne!(terminal["status"], "cancelled");
                    assert!(started.elapsed() >= Duration::from_millis(300));
                    assert_eq!(terminal["capabilityCounts"]["running"], 0);
                    let mut capability_completed = false;
                    while let Ok(event) = events_rx.try_recv() {
                        capability_completed |=
                            matches!(event, RuntimeEvent::CapabilityCompleted { .. });
                    }
                    assert!(capability_completed);
                    tokio::time::sleep(Duration::from_millis(900)).await;
                    assert!(
                        !marker.exists(),
                        "marker created after terminal: {terminal}; elapsed={:?}",
                        started.elapsed()
                    );
                }
            })
            .await;
    }

    #[tokio::test(flavor = "current_thread")]
    async fn top_level_exits_wait_for_detached_process_tree_cleanup() {
        tokio::task::LocalSet::new()
            .run_until(async {
                for provider_failure in [true, false] {
                    let cwd = tempfile::tempdir().unwrap();
                    let marker = cwd.path().join("late-session.txt");
                    let (home, host, registry) = child_test_host(cwd.path()).await;
                    let options = RunOptions {
                        workspace: cwd.path().to_owned(),
                        config_path: home.path().join("config.js"),
                        session_id: None,
                        output_schema: None,
                        observability: None,
                    };
                    let state = SessionState {
                        messages: Vec::new(),
                        model: "test-model".into(),
                        reasoning: "low".into(),
                        service_tier: "default".into(),
                        compactions: 0,
                    };
                    let session_cancellation = CancellationToken::new();
                    let jobs = Arc::new(Mutex::new(HashMap::new()));
                    let command = format!(
                        "sh -c 'trap \"sleep 1; touch {}; exit\" TERM; sleep 1; touch {}' & wait",
                        marker.display(),
                        marker.display()
                    );
                    let code = format!(
                        "exec({{command: {}}}); while (true) {{}}",
                        serde_json::to_string(&command).unwrap()
                    );
                    let detached = handle_compute_tool(
                        "compute",
                        json!({ "code": code, "detachAfterMs": 0 }),
                        host,
                        &registry,
                        &options,
                        &state,
                        "top-level-session",
                        "top-level-tool",
                        &session_cancellation,
                        Arc::clone(&jobs),
                        mpsc::unbounded_channel().0,
                        mpsc::unbounded_channel().0,
                    )
                    .await;
                    assert_eq!(detached["status"], "running");
                    tokio::time::sleep(Duration::from_millis(100)).await;

                    let original = if provider_failure {
                        Err(anyhow::anyhow!("original provider failure"))
                    } else {
                        // A closed steering channel is a successful top-level exit.
                        Ok(())
                    };
                    let started = Instant::now();
                    let result = tokio::time::timeout(
                        Duration::from_secs(3),
                        finish_session(original, session_cancellation, Arc::clone(&jobs)),
                    )
                    .await
                    .expect("session cleanup hung");
                    if provider_failure {
                        assert_eq!(
                            format!("{:#}", result.unwrap_err()),
                            "original provider failure"
                        );
                    } else {
                        result.unwrap();
                    }
                    assert!(started.elapsed() >= Duration::from_millis(250));
                    let job = jobs.lock().await.values().next().unwrap().clone();
                    let terminal = job_snapshot(&job, None).await;
                    assert_eq!(terminal["status"], "cancelled");
                    assert_eq!(terminal["capabilityCounts"]["running"], 0);
                    tokio::time::sleep(Duration::from_millis(900)).await;
                    assert!(!marker.exists(), "delayed process marker was created");
                }
            })
            .await;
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
            exposures: phi_js::RegistryExposures { direct_exec: false },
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
            agent_profiles: Vec::new(),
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
