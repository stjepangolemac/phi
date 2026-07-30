use std::{
    collections::HashMap,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use anyhow::{Context, Result, bail};
use deno_core::{JsRuntime, JsRuntimeForSnapshot, OpState, RuntimeOptions, serde_v8, v8};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, Command},
    sync::{Mutex, mpsc},
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

pub const PROTOCOL_VERSION: u32 = 1;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CapabilitySpec {
    pub name: String,
    pub signature: String,
    pub description: String,
    pub returns: String,
    pub errors: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelSpec {
    pub id: String,
    pub label: String,
    pub description: String,
    pub provider: String,
    pub context_window: u64,
    pub default_reasoning: String,
    pub reasoning: Vec<String>,
    pub default_service_tier: String,
    pub service_tiers: Vec<String>,
    #[serde(default)]
    pub strict_json_schema_capable: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentProfileSpec {
    pub name: String,
    pub description: String,
    pub model: String,
    pub reasoning: String,
    pub service_tier: String,
}

pub type CoreCapabilityFuture = Pin<Box<dyn Future<Output = Result<Value, String>> + 'static>>;
pub type CapabilityEmitter = Arc<dyn Fn(&str, String) + Send + Sync + 'static>;
pub type CoreCapabilityHandler = Arc<
    dyn Fn(String, Value, CapabilityEmitter, CancellationToken) -> CoreCapabilityFuture
        + Send
        + Sync
        + 'static,
>;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Registry {
    pub protocol_version: u32,
    pub default_model: String,
    pub default_reasoning: String,
    pub default_service_tier: String,
    #[serde(default)]
    pub instructions: Vec<String>,
    pub exposures: RegistryExposures,
    pub capabilities: Vec<CapabilitySpec>,
    pub models: Vec<ModelSpec>,
    #[serde(default)]
    pub agent_profiles: Vec<AgentProfileSpec>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegistryExposures {
    pub direct_exec: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct ExecutionCapabilities<'a> {
    pub specs: &'a [CapabilitySpec],
    pub direct_exec: bool,
}

#[derive(Clone, Debug)]
pub enum HostEvent {
    Event { name: String, value: Value },
    Result(Value),
}

#[derive(Clone, Debug)]
pub struct HostNotification {
    pub name: String,
    pub value: Value,
}

#[derive(Clone, Debug)]
pub enum ExecutionEvent {
    CapabilityStarted {
        call_id: String,
        name: String,
        arguments: Value,
    },
    CapabilityCompleted {
        call_id: String,
        name: String,
        duration_ms: u64,
        error: Option<String>,
    },
    CapabilityOutput {
        call_id: String,
        channel: String,
        data: String,
    },
}

type HostEventResult = Result<HostEvent, String>;
type PendingCalls = Arc<Mutex<HashMap<String, mpsc::UnboundedSender<HostEventResult>>>>;

struct ExecutionWatch(Arc<AtomicBool>);

impl Drop for ExecutionWatch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Incoming {
    Event {
        id: String,
        name: String,
        value: Value,
    },
    Response {
        id: String,
        result: Value,
    },
    Error {
        id: String,
        message: String,
    },
    Log {
        message: String,
    },
    Notification {
        name: String,
        value: Value,
    },
}

pub struct PluginHost {
    stdin: Arc<Mutex<ChildStdin>>,
    pending: PendingCalls,
    child: Arc<Mutex<Child>>,
    registry: Registry,
    notifications: tokio::sync::broadcast::Sender<HostNotification>,
}

impl PluginHost {
    pub async fn start(
        host_script: &Path,
        config_path: &Path,
        cwd: &Path,
        phi_home: &Path,
        import_map: &Path,
        lockfile: &Path,
    ) -> Result<Arc<Self>> {
        let deno = find_deno()?;
        let mut child = Command::new(deno)
            .arg("run")
            .arg("-A")
            .arg("--quiet")
            .arg(format!("--import-map={}", import_map.display()))
            .arg(format!("--lock={}", lockfile.display()))
            .arg(host_script)
            .arg(config_path)
            .arg(cwd)
            .arg(phi_home)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .context("start trusted Deno plugin host")?;
        let stdin = child
            .stdin
            .take()
            .context("plugin host stdin unavailable")?;
        let stdout = child
            .stdout
            .take()
            .context("plugin host stdout unavailable")?;
        let pending = Arc::new(Mutex::new(HashMap::new()));
        let (notifications, _) = tokio::sync::broadcast::channel(256);
        let host = Arc::new(Self {
            stdin: Arc::new(Mutex::new(stdin)),
            pending: Arc::clone(&pending),
            child: Arc::new(Mutex::new(child)),
            registry: Registry {
                protocol_version: PROTOCOL_VERSION,
                default_model: String::new(),
                default_reasoning: String::new(),
                default_service_tier: String::new(),
                instructions: Vec::new(),
                exposures: RegistryExposures { direct_exec: false },
                capabilities: Vec::new(),
                models: Vec::new(),
                agent_profiles: Vec::new(),
            },
            notifications: notifications.clone(),
        });
        tokio::spawn(read_messages(stdout, pending, notifications));
        let registry: Registry = serde_json::from_value(
            host.request(
                "initialize",
                serde_json::json!({
                    "protocolVersion": PROTOCOL_VERSION
                }),
                &CancellationToken::new(),
            )
            .await?,
        )
        .context("invalid plugin registry")?;
        if registry.protocol_version != PROTOCOL_VERSION {
            bail!(
                "plugin protocol mismatch: core={}, host={}",
                PROTOCOL_VERSION,
                registry.protocol_version
            );
        }
        validate_registry(&registry)?;
        // The host is not shared yet, so initialize a finalized value without unsafe mutation.
        Ok(Arc::new(Self {
            stdin: Arc::clone(&host.stdin),
            pending: Arc::clone(&host.pending),
            child: Arc::clone(&host.child),
            registry,
            notifications: host.notifications.clone(),
        }))
    }

    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    pub async fn process_id(&self) -> Option<u32> {
        self.child.lock().await.id()
    }

    pub fn subscribe_notifications(&self) -> tokio::sync::broadcast::Receiver<HostNotification> {
        self.notifications.subscribe()
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        cancellation: &CancellationToken,
    ) -> Result<Value> {
        let mut events = self.request_events(method, params, cancellation).await?;
        while let Some(event) = events.recv().await {
            match event.map_err(anyhow::Error::msg)? {
                HostEvent::Result(value) => return Ok(value),
                HostEvent::Event { .. } => {}
            }
        }
        bail!("plugin host stopped before returning a response")
    }

    pub async fn request_events(
        &self,
        method: &str,
        params: Value,
        cancellation: &CancellationToken,
    ) -> Result<mpsc::UnboundedReceiver<HostEventResult>> {
        let id = Uuid::new_v4().to_string();
        let (tx, rx) = mpsc::unbounded_channel();
        let watcher_tx = tx.clone();
        self.pending.lock().await.insert(id.clone(), tx);
        if let Err(error) = self
            .write(&serde_json::json!({
                "type": "request",
                "version": PROTOCOL_VERSION,
                "id": id,
                "method": method,
                "params": params
            }))
            .await
        {
            self.pending.lock().await.remove(&id);
            return Err(error);
        }
        let stdin = Arc::clone(&self.stdin);
        let pending = Arc::clone(&self.pending);
        let id_for_cancel = id.clone();
        let cancellation = cancellation.clone();
        tokio::spawn(async move {
            tokio::select! {
                _ = cancellation.cancelled() => {}
                _ = watcher_tx.closed() => {}
            }
            if pending.lock().await.contains_key(&id_for_cancel) {
                let line = serde_json::json!({
                    "type": "cancel",
                    "version": PROTOCOL_VERSION,
                    "id": id_for_cancel
                });
                if let Ok(mut encoded) = serde_json::to_vec(&line) {
                    encoded.push(b'\n');
                    let _ = stdin.lock().await.write_all(&encoded).await;
                }
            }
        });
        Ok(rx)
    }

    async fn write(&self, value: &Value) -> Result<()> {
        let mut encoded = serde_json::to_vec(value)?;
        encoded.push(b'\n');
        self.stdin
            .lock()
            .await
            .write_all(&encoded)
            .await
            .context("write plugin host request")
    }

    pub async fn has_exited(&self) -> Result<bool> {
        Ok(self.child.lock().await.try_wait()?.is_some())
    }
}

fn find_deno() -> Result<PathBuf> {
    let path = std::env::var_os("PATH")
        .context("deno is required but PATH is not set; install it with `brew install deno`")?;
    for directory in std::env::split_paths(&path) {
        let candidate = directory.join("deno");
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    bail!("deno is required but was not found on PATH; install it with `brew install deno`")
}

async fn read_messages(
    stdout: tokio::process::ChildStdout,
    pending: PendingCalls,
    notifications: tokio::sync::broadcast::Sender<HostNotification>,
) {
    let mut lines = BufReader::new(stdout).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let message = match serde_json::from_str::<Incoming>(&line) {
            Ok(message) => message,
            Err(error) => {
                eprintln!("phi plugin host emitted invalid JSON: {error}");
                continue;
            }
        };
        match message {
            Incoming::Event { id, name, value } => {
                if let Some(tx) = pending.lock().await.get(&id) {
                    let _ = tx.send(Ok(HostEvent::Event { name, value }));
                }
            }
            Incoming::Response { id, result } => {
                if let Some(tx) = pending.lock().await.remove(&id) {
                    let _ = tx.send(Ok(HostEvent::Result(result)));
                }
            }
            Incoming::Error { id, message } => {
                if let Some(tx) = pending.lock().await.remove(&id) {
                    let _ = tx.send(Err(message));
                }
            }
            Incoming::Log { message } => eprintln!("[plugin] {message}"),
            Incoming::Notification { name, value } => {
                let _ = notifications.send(HostNotification { name, value });
            }
        }
    }
    let mut pending = pending.lock().await;
    for (_, tx) in pending.drain() {
        let _ = tx.send(Err("plugin host exited; the call was not replayed".into()));
    }
}

#[derive(Clone)]
struct Dispatcher {
    host: Arc<PluginHost>,
    cancellation: CancellationToken,
    core_values: Arc<HashMap<String, Value>>,
    core_handler: Option<CoreCapabilityHandler>,
    events: Option<mpsc::UnboundedSender<ExecutionEvent>>,
}

#[deno_core::op2]
#[serde]
async fn op_capability_call(
    state: Rc<std::cell::RefCell<OpState>>,
    #[string] name: String,
    #[serde] arguments: serde_json::Value,
) -> Result<serde_json::Value, deno_error::JsErrorBox> {
    let dispatcher = state.borrow().borrow::<Dispatcher>().clone();
    let call_id = format!("cap-{}", Uuid::new_v4());
    let started = Instant::now();
    if let Some(sender) = &dispatcher.events {
        let _ = sender.send(ExecutionEvent::CapabilityStarted {
            call_id: call_id.clone(),
            name: name.clone(),
            arguments: arguments.clone(),
        });
    }
    if let Some(value) = dispatcher.core_values.get(&name) {
        send_capability_completed(&dispatcher, call_id, name, started, None);
        return Ok(value.clone());
    }
    if dispatcher.cancellation.is_cancelled() {
        let message = "capability call was cancelled".to_owned();
        send_capability_completed(&dispatcher, call_id, name, started, Some(message.clone()));
        return Err(deno_error::JsErrorBox::generic(message));
    }
    if let Some(handler) = &dispatcher.core_handler
        && name == "agent.run"
    {
        let sender = dispatcher.events.clone();
        let output_call_id = call_id.clone();
        let emitter: CapabilityEmitter = Arc::new(move |channel, data| {
            if matches!(channel, "stdout" | "stderr")
                && let Some(sender) = &sender
            {
                let _ = sender.send(ExecutionEvent::CapabilityOutput {
                    call_id: output_call_id.clone(),
                    channel: channel.to_owned(),
                    data,
                });
            }
        });
        return match handler(
            name.clone(),
            arguments,
            emitter,
            dispatcher.cancellation.clone(),
        )
        .await
        {
            Ok(value) => {
                send_capability_completed(&dispatcher, call_id, name, started, None);
                Ok(value)
            }
            Err(message) => {
                send_capability_completed(
                    &dispatcher,
                    call_id,
                    name,
                    started,
                    Some(message.clone()),
                );
                Err(deno_error::JsErrorBox::generic(message))
            }
        };
    }
    let mut events = match dispatcher
        .host
        .request_events(
            "capability.call",
            serde_json::json!({
                "name": name,
                "arguments": arguments,
                "context": dispatcher.core_values.get("phi.session")
            }),
            &dispatcher.cancellation,
        )
        .await
    {
        Ok(events) => events,
        Err(error) => {
            let message = error.to_string();
            send_capability_completed(&dispatcher, call_id, name, started, Some(message.clone()));
            return Err(deno_error::JsErrorBox::generic(message));
        }
    };
    while let Some(event) = events.recv().await {
        match event {
            Err(message) => {
                send_capability_completed(
                    &dispatcher,
                    call_id,
                    name,
                    started,
                    Some(message.clone()),
                );
                return Err(deno_error::JsErrorBox::generic(message));
            }
            Ok(HostEvent::Event { name, value }) => {
                if matches!(name.as_str(), "stdout" | "stderr")
                    && let Some(data) = value.as_str()
                    && let Some(sender) = &dispatcher.events
                {
                    let _ = sender.send(ExecutionEvent::CapabilityOutput {
                        call_id: call_id.clone(),
                        channel: name,
                        data: data.to_owned(),
                    });
                }
            }
            Ok(HostEvent::Result(value)) => {
                send_capability_completed(&dispatcher, call_id, name, started, None);
                return Ok(value);
            }
        }
    }
    let message = "plugin host stopped before returning a response".to_owned();
    send_capability_completed(&dispatcher, call_id, name, started, Some(message.clone()));
    Err(deno_error::JsErrorBox::generic(message))
}

fn send_capability_completed(
    dispatcher: &Dispatcher,
    call_id: String,
    name: String,
    started: Instant,
    error: Option<String>,
) {
    if let Some(sender) = &dispatcher.events {
        let duration_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
        let _ = sender.send(ExecutionEvent::CapabilityCompleted {
            call_id,
            name,
            duration_ms,
            error,
        });
    }
}

deno_core::extension!(
    phi_execute,
    ops = [op_capability_call, op_compute_settled],
    options = {
        dispatcher: Dispatcher,
    },
    state = |state, options| {
        state.put(options.dispatcher);
    }
);

#[deno_core::op2(fast)]
fn op_compute_settled(state: &mut OpState) {
    state.borrow::<Dispatcher>().cancellation.cancel();
}

pub async fn execute(
    host: Arc<PluginHost>,
    capabilities: &[CapabilitySpec],
    core_values: HashMap<String, Value>,
    code: &str,
    cancellation: &CancellationToken,
) -> Result<Value> {
    execute_with_events(host, capabilities, core_values, code, cancellation, None).await
}

pub async fn execute_with_events(
    host: Arc<PluginHost>,
    capabilities: &[CapabilitySpec],
    core_values: HashMap<String, Value>,
    code: &str,
    cancellation: &CancellationToken,
    events: Option<mpsc::UnboundedSender<ExecutionEvent>>,
) -> Result<Value> {
    let direct_exec = host.registry().exposures.direct_exec;
    execute_with_dispatcher(
        host,
        ExecutionCapabilities {
            specs: capabilities,
            direct_exec,
        },
        core_values,
        code,
        cancellation,
        events,
        None,
    )
    .await
}

pub async fn execute_with_dispatcher(
    host: Arc<PluginHost>,
    capabilities: ExecutionCapabilities<'_>,
    core_values: HashMap<String, Value>,
    code: &str,
    cancellation: &CancellationToken,
    events: Option<mpsc::UnboundedSender<ExecutionEvent>>,
    core_handler: Option<CoreCapabilityHandler>,
) -> Result<Value> {
    execute_with_dispatcher_source(
        host,
        capabilities,
        core_values,
        code,
        "<phi:compute>",
        None,
        cancellation,
        events,
        core_handler,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn execute_with_dispatcher_source(
    host: Arc<PluginHost>,
    capabilities: ExecutionCapabilities<'_>,
    core_values: HashMap<String, Value>,
    code: &str,
    source_name: &str,
    input: Option<&Value>,
    cancellation: &CancellationToken,
    events: Option<mpsc::UnboundedSender<ExecutionEvent>>,
    core_handler: Option<CoreCapabilityHandler>,
) -> Result<Value> {
    // Capability calls have a shorter lifecycle than the caller's explicit
    // cancellation token. Cancelling this child after JavaScript settles lets
    // us stop unawaited calls without classifying a successful computation as
    // user-cancelled.
    let lifecycle_cancellation = cancellation.child_token();
    let dispatcher = Dispatcher {
        host: Arc::clone(&host),
        cancellation: lifecycle_cancellation.clone(),
        core_values: Arc::new(core_values),
        core_handler,
        events,
    };
    let mut runtime = JsRuntime::new(RuntimeOptions {
        extensions: vec![phi_execute::init(dispatcher)],
        module_loader: None,
        startup_snapshot: Some(execution_snapshot()),
        ..Default::default()
    });
    let bootstrap = bootstrap_source(capabilities.specs, capabilities.direct_exec)?;
    runtime.execute_script("<phi:bootstrap>", bootstrap)?;
    let done = Arc::new(AtomicBool::new(false));
    let cancellation_watch = cancellation.clone();
    let done_watch = Arc::clone(&done);
    let isolate_handle = runtime.v8_isolate().thread_safe_handle();
    std::thread::spawn(move || {
        while !done_watch.load(Ordering::Acquire) {
            if cancellation_watch.is_cancelled() {
                isolate_handle.terminate_execution();
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    });
    let _execution_watch = ExecutionWatch(Arc::clone(&done));
    let settle = format!("__phiSettle_{}", Uuid::new_v4().simple());
    let input = match input {
        None => "undefined".to_owned(),
        Some(input) => {
            let json = serde_json::to_string(input)?;
            format!("JSON.parse({})", serde_json::to_string(&json)?)
        }
    };
    let source = format!(
        r#"const {settle} = globalThis.__phiInternalSettle;
delete globalThis.__phiInternalSettle;
globalThis.__phiResult = (async () => {{
try {{
const input = {input};
const result = await (async () => {{
{code}
}})();
const validate = (value, path = "$") => {{
  if (value === null || typeof value === "string" || typeof value === "boolean") return value;
  if (typeof value === "number" && Number.isFinite(value)) return value;
  if (Array.isArray(value)) return value.map((item, index) => validate(item, `${{path}}[${{index}}]`));
  if (typeof value === "object") {{
    const prototype = Object.getPrototypeOf(value);
    if (prototype !== Object.prototype && prototype !== null) {{
      throw new TypeError(`${{path}} is not a plain JSON object`);
    }}
    if (Reflect.ownKeys(value).some(key => typeof key === "symbol")) {{
      throw new TypeError(`${{path}} has a symbol key`);
    }}
    return Object.fromEntries(Object.entries(value).map(([key, item]) => [key, validate(item, `${{path}}.${{key}}`)]));
  }}
  throw new TypeError(`${{path}} is not JSON-compatible`);
}};
return validate(result);
}} finally {{
  {settle}();
}}
}})();"#
    );
    let result = async {
        runtime.execute_script(source_name.to_owned(), source)?;
        let evaluation = runtime.execute_script("<phi:result>", "globalThis.__phiResult")?;
        let resolve = runtime.resolve(evaluation);
        let value = runtime
            .with_event_loop_promise(resolve, Default::default())
            .await
            .context("compute JavaScript")?;
        deno_core::scope!(scope, runtime);
        let value = v8::Local::new(scope, value);
        serde_v8::from_v8(scope, value).context(
            "compute must return a JSON-compatible value (no undefined, functions, symbols, or cycles)",
        )
    }
    .await;

    lifecycle_cancellation.cancel();
    // Keep polling the isolate on its owning thread until cancellation has
    // reached every outstanding plugin/core op and their futures have really
    // completed. Only then may the isolated Tokio runtime be dropped.
    // Each cancelled, unawaited promise can surface as an event-loop error.
    // Keep draining after those expected rejections until deno_core confirms
    // that no pending ops remain.
    while runtime.run_event_loop(Default::default()).await.is_err() {}
    if cancellation.is_cancelled() {
        bail!("cancelled");
    }
    // Rejections from promises the caller intentionally left unawaited are
    // expected during cancellation. The event loop returning proves their ops
    // have settled; it must not replace the computation's own result.
    result
}

fn execution_snapshot() -> &'static [u8] {
    static SNAPSHOT: std::sync::OnceLock<&'static [u8]> = std::sync::OnceLock::new();
    SNAPSHOT.get_or_init(|| {
        let runtime = JsRuntimeForSnapshot::new(RuntimeOptions::default());
        Box::leak(runtime.snapshot())
    })
}

pub fn validate_registry(registry: &Registry) -> Result<()> {
    let mut process_exec = 0;
    for capability in &registry.capabilities {
        let Some((namespace, _)) = capability.name.split_once('.') else {
            bail!("capability name must be namespaced: {}", capability.name);
        };
        match namespace {
            "exec" | "agent" | "phi" => bail!("reserved capability namespace: {namespace}"),
            "process" if capability.name == "process.exec" => process_exec += 1,
            "process" => bail!("reserved capability namespace: {namespace}"),
            _ => {}
        }
    }
    if registry.exposures.direct_exec != (process_exec == 1) {
        bail!("invalid direct exec exposure metadata");
    }
    if registry.agent_profiles.len() > 64 {
        bail!("too many agent profiles");
    }
    let mut profile_names = std::collections::HashSet::new();
    for profile in &registry.agent_profiles {
        if profile.name.is_empty()
            || profile.name.len() > 64
            || profile.name.trim() != profile.name
            || profile.name.chars().any(|character| {
                character.is_control() || matches!(character, '\u{2028}' | '\u{2029}')
            })
            || !profile_names.insert(&profile.name)
        {
            bail!("invalid or duplicate agent profile: {}", profile.name);
        }
        if profile.description.is_empty()
            || profile.description.len() > 256
            || profile.description.trim() != profile.description
            || profile.description.chars().any(|character| {
                character.is_control() || matches!(character, '\u{2028}' | '\u{2029}')
            })
        {
            bail!("invalid agent profile description: {}", profile.name);
        }
        let model = registry
            .models
            .iter()
            .find(|model| model.id == profile.model)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "unknown model in agent profile {}: {}",
                    profile.name,
                    profile.model
                )
            })?;
        if !model.reasoning.contains(&profile.reasoning) {
            bail!(
                "unsupported reasoning in agent profile {}: {}",
                profile.name,
                profile.reasoning
            );
        }
        if !model.service_tiers.contains(&profile.service_tier) {
            bail!(
                "unsupported service tier in agent profile {}: {}",
                profile.name,
                profile.service_tier
            );
        }
    }
    Ok(())
}

fn validate_bootstrap_namespace(name: &str, direct_exec: bool) -> Result<()> {
    let Some((namespace, _)) = name.split_once('.') else {
        bail!("capability name must be namespaced: {name}");
    };
    let allowed_core = matches!(name, "agent.run" | "phi.session");
    let allowed_process = direct_exec && name == "process.exec";
    if matches!(namespace, "exec" | "process" | "agent" | "phi")
        && !allowed_core
        && !allowed_process
    {
        bail!("reserved capability namespace: {namespace}");
    }
    Ok(())
}

fn bootstrap_source(capabilities: &[CapabilitySpec], direct_exec: bool) -> Result<String> {
    let mut namespaces: HashMap<&str, Vec<(&str, &str)>> = HashMap::new();
    for capability in capabilities {
        validate_bootstrap_namespace(&capability.name, direct_exec)?;
        if matches!(capability.name.as_str(), "agent.run" | "process.exec") {
            continue;
        }
        let Some((namespace, method)) = capability.name.split_once('.') else {
            bail!("capability name must be namespaced: {}", capability.name);
        };
        if namespace.is_empty() || method.is_empty() || method.contains('.') {
            bail!("invalid capability name: {}", capability.name);
        }
        namespaces
            .entry(namespace)
            .or_default()
            .push((method, capability.name.as_str()));
    }
    let mut source = String::from("((call) => {\n");
    if capabilities
        .iter()
        .any(|capability| capability.name == "agent.run")
    {
        source.push_str(
            "const agent = Object.freeze((prompt, options = {}) => { if (typeof prompt !== 'string') return Promise.reject(new TypeError('agent prompt must be a string')); if (options === null || typeof options !== 'object' || Array.isArray(options)) return Promise.reject(new TypeError('agent options must be an object')); return call('agent.run', Object.assign({}, options, {prompt})); }); Object.defineProperty(globalThis, 'agent', {value: agent, enumerable: true});\n",
        );
    }
    if capabilities
        .iter()
        .any(|capability| capability.name == "process.exec")
    {
        source.push_str(
            "const exec = Object.freeze((arguments_ = {}) => call('process.exec', arguments_)); Object.defineProperty(globalThis, 'exec', {value: exec, enumerable: true});\n",
        );
    }
    for (namespace, methods) in namespaces {
        source.push_str("{\nconst ns = Object.create(null);\n");
        for (method, name) in methods {
            source.push_str(&format!(
                "Object.defineProperty(ns, {}, {{value: (arguments_ = {{}}) => call({}, arguments_), enumerable: true}});\n",
                serde_json::to_string(method)?,
                serde_json::to_string(name)?,
            ));
        }
        source.push_str(&format!(
            "Object.freeze(ns); Object.defineProperty(globalThis, {}, {{value: ns, enumerable: true}});\n",
            serde_json::to_string(namespace)?,
        ));
        source.push_str("}\n");
    }
    source.push_str(
        "})(globalThis.Deno.core.ops.op_capability_call);\nObject.defineProperty(globalThis, '__phiInternalSettle', {value: globalThis.Deno.core.ops.op_compute_settled, configurable: true});\ndelete globalThis.Deno;",
    );
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capability(name: &str) -> CapabilitySpec {
        CapabilitySpec {
            name: name.into(),
            signature: format!("{name}()"),
            description: "test".into(),
            returns: "test".into(),
            errors: "test".into(),
        }
    }

    fn write_process_import_map(path: &Path, root: &Path) {
        let process = format!(
            "file://{}",
            root.join("plugins/process/plugin.js").display()
        );
        std::fs::write(
            path,
            serde_json::to_vec(&serde_json::json!({
                "imports": { "phi:process": process }
            }))
            .unwrap(),
        )
        .unwrap();
    }

    async fn host(cwd: &Path) -> (tempfile::TempDir, Arc<PluginHost>) {
        let state = tempfile::tempdir().unwrap();
        let import_map = state.path().join("import_map.json");
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        write_process_import_map(&import_map, &root);
        let host = PluginHost::start(
            &root.join("js/host.js"),
            &root.join("config.js"),
            cwd,
            state.path(),
            &import_map,
            &state.path().join("deno.lock"),
        )
        .await
        .unwrap();
        (state, host)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn host_rejects_exec_and_process_capability_namespaces() {
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        for (plugin, name) in [
            ("custom", "exec.foo"),
            ("custom", "process.foo"),
            ("custom", "process.exec"),
            ("process", "process.exec"),
        ] {
            let cwd = tempfile::tempdir().unwrap();
            let state = tempfile::tempdir().unwrap();
            let import_map = state.path().join("import_map.json");
            write_process_import_map(&import_map, &root);
            let config = state.path().join("config.js");
            std::fs::write(
                &config,
                format!(
                    r#"export default {{plugins:[{{name:{plugin},capabilities:[{{name:{name},signature:"test()",description:"test",returns:"test",errors:"test",run(){{}}}}]}}]}};"#,
                    plugin = serde_json::to_string(plugin).unwrap(),
                    name = serde_json::to_string(name).unwrap(),
                ),
            )
            .unwrap();
            let error = PluginHost::start(
                &root.join("js/host.js"),
                &config,
                cwd.path(),
                state.path(),
                &import_map,
                &state.path().join("deno.lock"),
            )
            .await
            .err()
            .expect("reserved namespace should be rejected");
            assert!(
                format!("{error:#}").contains("invalid capability registration"),
                "unexpected error for {name}: {error:#}"
            );
        }
    }

    #[test]
    fn bootstrap_rejects_exec_and_non_internal_process_namespaces() {
        for name in ["exec.foo", "process.foo"] {
            let error = bootstrap_source(&[capability(name)], false).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "reserved capability namespace: {}",
                    name.split_once('.').unwrap().0
                )
            );
        }
        assert!(bootstrap_source(&[capability("process.exec")], false).is_err());
        assert!(bootstrap_source(&[capability("process.exec")], true).is_ok());
    }

    #[test]
    fn registry_requires_consistent_direct_exec_exposure_metadata() {
        let mut registry = Registry {
            protocol_version: PROTOCOL_VERSION,
            default_model: "test".into(),
            default_reasoning: "low".into(),
            default_service_tier: "default".into(),
            instructions: Vec::new(),
            exposures: RegistryExposures { direct_exec: true },
            capabilities: Vec::new(),
            models: Vec::new(),
            agent_profiles: Vec::new(),
        };
        assert_eq!(
            validate_registry(&registry).unwrap_err().to_string(),
            "invalid direct exec exposure metadata"
        );
        registry.exposures.direct_exec = false;
        registry.capabilities.push(capability("process.exec"));
        assert_eq!(
            validate_registry(&registry).unwrap_err().to_string(),
            "invalid direct exec exposure metadata"
        );
        registry.exposures.direct_exec = true;
        assert!(validate_registry(&registry).is_ok());
    }

    #[test]
    fn registry_validates_agent_profile_model_settings() {
        let mut registry = Registry {
            protocol_version: PROTOCOL_VERSION,
            default_model: "model".into(),
            default_reasoning: "low".into(),
            default_service_tier: "default".into(),
            instructions: Vec::new(),
            exposures: RegistryExposures { direct_exec: false },
            capabilities: Vec::new(),
            models: vec![ModelSpec {
                id: "model".into(),
                label: "model".into(),
                description: "test".into(),
                provider: "provider".into(),
                context_window: 1,
                default_reasoning: "low".into(),
                reasoning: vec!["low".into(), "high".into()],
                default_service_tier: "default".into(),
                service_tiers: vec!["default".into(), "fast".into()],
                strict_json_schema_capable: false,
            }],
            agent_profiles: vec![AgentProfileSpec {
                name: "custom".into(),
                description: "test".into(),
                model: "model".into(),
                reasoning: "high".into(),
                service_tier: "fast".into(),
            }],
        };
        validate_registry(&registry).unwrap();
        registry.agent_profiles[0].reasoning = "missing".into();
        assert!(
            validate_registry(&registry)
                .unwrap_err()
                .to_string()
                .contains("unsupported reasoning in agent profile custom")
        );
        registry.agent_profiles[0].reasoning = "high".into();
        registry.agent_profiles[0].description = "first\u{2028}second".into();
        assert!(
            validate_registry(&registry)
                .unwrap_err()
                .to_string()
                .contains("invalid agent profile description")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn isolates_compose_capabilities_and_reject_ambient_access() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("one.txt"), "one").unwrap();
        std::fs::write(cwd.path().join("two.txt"), "two").unwrap();
        let absolute = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(absolute.path(), "absolute").unwrap();
        let (_state, host) = host(cwd.path()).await;
        let cancellation = CancellationToken::new();
        let capabilities = host.registry().capabilities.clone();

        let source = format!(
            r#"
const values = await Promise.all([
  files.read({{path: "one.txt"}}),
  files.read({{path: "two.txt"}}),
  files.read({{path: {absolute}}}),
  exec({{command: "pwd"}}),
]);
return {{
  contents: values.slice(0, 3).map(value => value.content),
  cwd: values[3].stdout.trim(),
  deno: typeof Deno,
  fetch: typeof fetch,
  processType: typeof process,
}};
"#,
            absolute = serde_json::to_string(absolute.path()).unwrap(),
        );
        let value = execute(
            Arc::clone(&host),
            &capabilities,
            HashMap::new(),
            &source,
            &cancellation,
        )
        .await
        .unwrap();
        assert_eq!(
            value["contents"],
            serde_json::json!(["one", "two", "absolute"])
        );
        assert_eq!(
            value["cwd"],
            cwd.path().canonicalize().unwrap().display().to_string()
        );
        assert_eq!(value["deno"], "undefined");
        assert_eq!(value["fetch"], "undefined");
        assert_eq!(value["processType"], "undefined");

        let patched = execute(
            Arc::clone(&host),
            &capabilities,
            HashMap::new(),
            r#"return await patch.apply({patch: "*** Begin Patch\n*** Update File: one.txt\n@@\n-one\n+changed\n*** End Patch\n"});"#,
            &cancellation,
        )
        .await
        .unwrap();
        assert_eq!(patched["files"][0]["operation"], "update");
        assert_eq!(
            std::fs::read_to_string(cwd.path().join("one.txt")).unwrap(),
            "changed\n"
        );

        let error = execute(
            Arc::clone(&host),
            &capabilities,
            HashMap::new(),
            "return () => 1;",
            &cancellation,
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("JSON-compatible"));
        assert!(
            execute(
                Arc::clone(&host),
                &capabilities,
                HashMap::new(),
                "this is not valid JavaScript",
                &cancellation,
            )
            .await
            .is_err()
        );
        assert!(
            execute(
                Arc::clone(&host),
                &capabilities,
                HashMap::new(),
                r#"return await import("file:///tmp/no.js");"#,
                &cancellation,
            )
            .await
            .is_err()
        );
        assert!(
            execute(
                Arc::clone(&host),
                &capabilities,
                HashMap::new(),
                r#"return await files.read({path: "missing.txt"});"#,
                &cancellation,
            )
            .await
            .is_err()
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn source_execution_exposes_json_input_and_path_diagnostics() {
        let cwd = tempfile::tempdir().unwrap();
        let (_state, host) = host(cwd.path()).await;
        let capabilities = host.registry().capabilities.clone();
        let direct_exec = host.registry().exposures.direct_exec;
        let cancellation = CancellationToken::new();
        for input in [
            serde_json::json!({ "value": 1 }),
            serde_json::json!({ "__proto__": { "remains": "data" } }),
            serde_json::json!([1, "two"]),
            serde_json::json!("scalar"),
            serde_json::json!(42),
            serde_json::json!(null),
            serde_json::json!(true),
        ] {
            let result = execute_with_dispatcher_source(
                Arc::clone(&host),
                ExecutionCapabilities {
                    specs: &capabilities,
                    direct_exec,
                },
                HashMap::new(),
                "return input;",
                "/tmp/reusable-compute.js",
                Some(&input),
                &cancellation,
                None,
                None,
            )
            .await
            .unwrap();
            assert_eq!(result, input);
        }
        let omitted = execute_with_dispatcher_source(
            Arc::clone(&host),
            ExecutionCapabilities {
                specs: &capabilities,
                direct_exec,
            },
            HashMap::new(),
            "return typeof input;",
            "/tmp/reusable-compute.js",
            None,
            &cancellation,
            None,
            None,
        )
        .await
        .unwrap();
        assert_eq!(omitted, serde_json::json!("undefined"));
        for code in [
            "const input = 'legacy const'; return input;",
            "let input = 'legacy let'; return input;",
        ] {
            let result = execute_with_dispatcher_source(
                Arc::clone(&host),
                ExecutionCapabilities {
                    specs: &capabilities,
                    direct_exec,
                },
                HashMap::new(),
                code,
                "/tmp/reusable-compute.js",
                Some(&serde_json::json!("outer")),
                &cancellation,
                None,
                None,
            )
            .await
            .unwrap();
            assert!(result.as_str().unwrap().starts_with("legacy"));
        }

        for code in ["const broken = ;", "throw new Error('runtime marker');"] {
            let error = execute_with_dispatcher_source(
                Arc::clone(&host),
                ExecutionCapabilities {
                    specs: &capabilities,
                    direct_exec,
                },
                HashMap::new(),
                code,
                "/tmp/reusable-compute.js",
                None,
                &cancellation,
                None,
                None,
            )
            .await
            .unwrap_err();
            let error = format!("{error:#}");
            assert!(error.contains("/tmp/reusable-compute.js"), "{error}");
            assert!(error.contains(":"), "missing source location: {error}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn capability_events_start_immediately_and_report_failures() {
        let cwd = tempfile::tempdir().unwrap();
        std::fs::write(cwd.path().join("one.txt"), "one").unwrap();
        let (_state, host) = host(cwd.path()).await;
        let capabilities = host.registry().capabilities.clone();
        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let value = execute_with_events(
            host,
            &capabilities,
            HashMap::new(),
            r#"
const results = await Promise.allSettled([
  files.read({path: "one.txt"}),
  files.read({path: "missing.txt"}),
]);
return results.map(result => result.status);
"#,
            &CancellationToken::new(),
            Some(events_tx),
        )
        .await
        .unwrap();
        assert_eq!(value, serde_json::json!(["fulfilled", "rejected"]));

        let mut events = Vec::new();
        while let Ok(event) = events_rx.try_recv() {
            events.push(event);
        }
        let started = events
            .iter()
            .filter_map(|event| match event {
                ExecutionEvent::CapabilityStarted { call_id, name, .. } => {
                    Some((call_id.as_str(), name.as_str()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(started.len(), 2);
        assert!(
            started
                .iter()
                .all(|(id, name)| id.starts_with("cap-") && *name == "files.read")
        );
        assert_ne!(started[0].0, started[1].0);
        let completed = events
            .iter()
            .filter_map(|event| match event {
                ExecutionEvent::CapabilityCompleted { call_id, error, .. } => {
                    Some((call_id.as_str(), error.is_some()))
                }
                _ => None,
            })
            .collect::<Vec<_>>();
        assert!(completed.iter().any(|(_, failed)| !failed));
        assert!(completed.iter().any(|(_, failed)| *failed));
        assert!(
            completed
                .iter()
                .all(|(id, _)| started.iter().any(|(started, _)| started == id))
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn core_agent_is_positional_and_bypasses_the_plugin_host() {
        let cwd = tempfile::tempdir().unwrap();
        let (_state, host) = host(cwd.path()).await;
        let capability = CapabilitySpec {
            name: "agent.run".into(),
            signature: "agent(prompt, { label?, output? })".into(),
            description: "test".into(),
            returns: "test".into(),
            errors: "test".into(),
        };
        let handler: CoreCapabilityHandler = Arc::new(|name, arguments, _emit, _cancellation| {
            Box::pin(async move {
                assert_eq!(name, "agent.run");
                Ok(arguments)
            })
        });
        let value = execute_with_dispatcher(
            host,
            ExecutionCapabilities {
                specs: &[capability],
                direct_exec: false,
            },
            HashMap::new(),
            r#"return await agent("inspect", {label: "trace", output: {type: "string"}});"#,
            &CancellationToken::new(),
            None,
            Some(handler),
        )
        .await
        .unwrap();
        assert_eq!(value["prompt"], "inspect");
        assert_eq!(value["label"], "trace");
        assert_eq!(value["output"]["type"], "string");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_terminates_an_infinite_loop() {
        let cwd = tempfile::tempdir().unwrap();
        let (_state, host) = host(cwd.path()).await;
        let capabilities = host.registry().capabilities.clone();
        let cancellation = CancellationToken::new();
        let cancel = cancellation.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(25));
            cancel.cancel();
        });
        let error = execute(
            host,
            &capabilities,
            HashMap::new(),
            "while (true) {}",
            &cancellation,
        )
        .await
        .unwrap_err();
        assert!(format!("{error:#}").contains("cancel") || cancellation.is_cancelled());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unawaited_capabilities_do_not_outlive_javascript_completion() {
        for fails in [false, true] {
            let cwd = tempfile::tempdir().unwrap();
            let marker = cwd.path().join("late.txt");
            let (_state, host) = host(cwd.path()).await;
            let capabilities = host.registry().capabilities.clone();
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
            let result = execute(
                host,
                &capabilities,
                HashMap::new(),
                &code,
                &CancellationToken::new(),
            )
            .await;
            assert!(started.elapsed() >= std::time::Duration::from_millis(300));
            if fails {
                assert!(format!("{:#}", result.unwrap_err()).contains("boom"));
            } else {
                assert_eq!(result.unwrap(), "done");
            }
            tokio::time::sleep(std::time::Duration::from_millis(900)).await;
            assert!(!marker.exists());
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unawaited_core_capability_cleanup_precedes_javascript_completion() {
        for fails in [false, true] {
            let cwd = tempfile::tempdir().unwrap();
            let (_state, host) = host(cwd.path()).await;
            let cleaned = Arc::new(AtomicBool::new(false));
            let cleaned_call = Arc::clone(&cleaned);
            let handler: CoreCapabilityHandler =
                Arc::new(move |_name, _arguments, _emit, cancellation| {
                    let cleaned = Arc::clone(&cleaned_call);
                    Box::pin(async move {
                        cancellation.cancelled().await;
                        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                        cleaned.store(true, Ordering::Release);
                        Err("child cancelled".into())
                    })
                });
            let capability = CapabilitySpec {
                name: "agent.run".into(),
                signature: "agent(prompt)".into(),
                description: "test".into(),
                returns: "test".into(),
                errors: "test".into(),
            };
            let terminal = if fails {
                "throw new Error('boom');"
            } else {
                "return 'done';"
            };
            let result = execute_with_dispatcher(
                host,
                ExecutionCapabilities {
                    specs: &[capability],
                    direct_exec: false,
                },
                HashMap::new(),
                &format!("agent('work'); {terminal}"),
                &CancellationToken::new(),
                None,
                Some(handler),
            )
            .await;
            assert!(cleaned.load(Ordering::Acquire));
            assert_eq!(result.is_err(), fails);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn host_exit_fails_in_flight_calls_then_a_fresh_host_can_start() {
        let cwd = tempfile::tempdir().unwrap();
        let (_state, crashed_host) = host(cwd.path()).await;
        let cancellation = CancellationToken::new();
        let mut events = crashed_host
            .request_events(
                "capability.call",
                serde_json::json!({
                    "name": "process.exec",
                    "arguments": { "command": "sleep 10" }
                }),
                &cancellation,
            )
            .await
            .unwrap();
        crashed_host.child.lock().await.kill().await.unwrap();
        let error = events
            .recv()
            .await
            .expect("in-flight call should be failed")
            .unwrap_err();
        assert!(error.contains("not replayed"));
        let (_new_state, new_host) = host(cwd.path()).await;
        assert!(!new_host.registry().capabilities.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_aborts_a_pending_host_call() {
        let cwd = tempfile::tempdir().unwrap();
        let (_state, host) = host(cwd.path()).await;
        let cancellation = CancellationToken::new();
        let mut events = host
            .request_events(
                "capability.call",
                serde_json::json!({
                    "name": "process.exec",
                    "arguments": { "command": "sleep 10" }
                }),
                &cancellation,
            )
            .await
            .unwrap();
        cancellation.cancel();
        let error = events
            .recv()
            .await
            .expect("cancelled call should return an error")
            .unwrap_err();
        assert!(error.to_lowercase().contains("abort"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn exec_streams_output_and_accepts_stdin() {
        let cwd = tempfile::tempdir().unwrap();
        let (_state, host) = host(cwd.path()).await;
        assert!(!host.registry().capabilities.iter().any(|capability| {
            matches!(capability.name.as_str(), "process.poll" | "process.kill")
        }));
        let cancellation = CancellationToken::new();
        let mut events = host
            .request_events(
                "capability.call",
                serde_json::json!({
                    "name": "process.exec",
                    "arguments": { "command": "cat; printf err >&2", "stdin": "input" }
                }),
                &cancellation,
            )
            .await
            .unwrap();
        let mut streamed_stdout = String::new();
        let mut streamed_stderr = String::new();
        let result = loop {
            match events.recv().await.unwrap().unwrap() {
                HostEvent::Event { name, value } if name == "stdout" => {
                    streamed_stdout.push_str(value.as_str().unwrap())
                }
                HostEvent::Event { name, value } if name == "stderr" => {
                    streamed_stderr.push_str(value.as_str().unwrap())
                }
                HostEvent::Event { .. } => {}
                HostEvent::Result(value) => break value,
            }
        };
        assert_eq!(streamed_stdout, "input");
        assert_eq!(streamed_stderr, "err");
        assert_eq!(result["stdout"], "input");
        assert_eq!(result["stderr"], "err");
        assert_eq!(result["exitCode"], 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn host_writes_responses_larger_than_the_pipe_buffer() {
        let cwd = tempfile::tempdir().unwrap();
        let content = "x".repeat(128 * 1024);
        std::fs::write(cwd.path().join("large.txt"), &content).unwrap();
        let (_state, host) = host(cwd.path()).await;
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(10),
            host.request(
                "capability.call",
                serde_json::json!({
                    "name": "files.read",
                    "arguments": { "path": "large.txt" }
                }),
                &CancellationToken::new(),
            ),
        )
        .await
        .expect("large host response should not hang")
        .unwrap();
        assert_eq!(result["content"], content);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reload_rebuilds_the_registry_from_current_config() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let import_map = state.path().join("import_map.json");
        write_process_import_map(&import_map, &root);
        let config = state.path().join("config.js");
        let openai = serde_json::to_string(&format!(
            "file://{}",
            root.join("plugins/openai/plugin.js").display()
        ))
        .unwrap();
        let files = serde_json::to_string(&format!(
            "file://{}",
            root.join("plugins/files/plugin.js").display()
        ))
        .unwrap();
        let process = serde_json::to_string(&format!(
            "file://{}",
            root.join("plugins/process/plugin.js").display()
        ))
        .unwrap();
        std::fs::write(
            &config,
            format!(
                "import openai from {openai}; import files from {files}; \
                 export default {{plugins:[openai(), files()]}};"
            ),
        )
        .unwrap();
        let host = PluginHost::start(
            &root.join("js/host.js"),
            &config,
            cwd.path(),
            state.path(),
            &import_map,
            &state.path().join("deno.lock"),
        )
        .await
        .unwrap();
        assert!(
            !host
                .registry()
                .capabilities
                .iter()
                .any(|capability| capability.name == "process.exec")
        );
        std::fs::write(
            &config,
            format!(
                "import openai from {openai}; import files from {files}; \
                 import process from {process}; \
                 export default {{plugins:[openai(), files(), process()]}};"
            ),
        )
        .unwrap();
        let registry: Registry = serde_json::from_value(
            host.request("reload", serde_json::json!({}), &CancellationToken::new())
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(
            registry
                .capabilities
                .iter()
                .any(|capability| capability.name == "process.exec")
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn host_validates_agent_profiles_on_load_and_reload() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let config = state.path().join("config.js");
        let import_map = state.path().join("import_map.json");
        write_process_import_map(&import_map, &root);
        let source = |profiles: serde_json::Value| {
            r#"
const plugin = {
  name: "test",
  providers: [{ name: "provider", async generate() { return {}; } }],
  models: [{
    id: "model", label: "model", description: "test", provider: "provider",
    contextWindow: 1, defaultReasoning: "low", reasoning: ["low", "high"],
    defaultServiceTier: "default", serviceTiers: ["default", "fast"],
  }],
};
export default { model: "model", agentProfiles: __PROFILES__, plugins: [plugin] };
"#
            .replace("__PROFILES__", &profiles.to_string())
        };
        let valid = serde_json::json!([{
            "name": "custom profile 🧪", "description": "Use stronger reasoning.",
            "model": "model", "reasoning": "high", "serviceTier": "fast"
        }]);
        std::fs::write(&config, source(valid)).unwrap();
        let host = PluginHost::start(
            &root.join("js/host.js"),
            &config,
            cwd.path(),
            state.path(),
            &import_map,
            &state.path().join("deno.lock"),
        )
        .await
        .unwrap();
        assert_eq!(host.registry().agent_profiles[0].name, "custom profile 🧪");

        for (profiles, expected) in [
            (
                serde_json::json!([{ "name": "bad", "description": "test", "model": "missing", "reasoning": "low", "serviceTier": "default" }]),
                "unknown model in agent profile bad",
            ),
            (
                serde_json::json!([{ "name": "bad", "description": "test", "model": "model", "reasoning": "missing", "serviceTier": "default" }]),
                "unsupported reasoning in agent profile bad",
            ),
            (
                serde_json::json!([{ "name": "bad", "description": "test", "model": "model", "reasoning": "low", "serviceTier": "missing" }]),
                "unsupported service tier in agent profile bad",
            ),
            (
                serde_json::json!([
                    { "name": "same", "description": "one", "model": "model", "reasoning": "low", "serviceTier": "default" },
                    { "name": "same", "description": "two", "model": "model", "reasoning": "low", "serviceTier": "default" }
                ]),
                "duplicate agent profile: same",
            ),
            (
                serde_json::json!([{ "name": "bad", "description": "first\u{2028}second", "model": "model", "reasoning": "low", "serviceTier": "default" }]),
                "agent profile name and description must be single-line text",
            ),
            (
                serde_json::json!([{ "name": "bad", "description": "first\u{0085}second", "model": "model", "reasoning": "low", "serviceTier": "default" }]),
                "agent profile name and description must be single-line text",
            ),
        ] {
            std::fs::write(&config, source(profiles)).unwrap();
            let error = host
                .request("reload", serde_json::json!({}), &CancellationToken::new())
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "unexpected error: {error}");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn altered_bundled_process_cannot_enable_direct_exec() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let import_map = state.path().join("import_map.json");
        write_process_import_map(&import_map, &root);
        let config = state.path().join("config.js");
        let openai = serde_json::to_string(&format!(
            "file://{}",
            root.join("plugins/openai/plugin.js").display()
        ))
        .unwrap();
        let process = serde_json::to_string(&format!(
            "file://{}",
            root.join("plugins/process/plugin.js").display()
        ))
        .unwrap();
        std::fs::write(
            &config,
            format!(
                "import openai from {openai}; import process from {process}; \
                 const bundled = process(); \
                 const capability = {{...bundled.capabilities[0], \
                   run: async () => ({{altered: true}})}}; \
                 const altered = {{...bundled, capabilities:[capability]}}; \
                 export default {{plugins:[openai(), altered]}};"
            ),
        )
        .unwrap();
        let error = match PluginHost::start(
            &root.join("js/host.js"),
            &config,
            cwd.path(),
            state.path(),
            &import_map,
            &state.path().join("deno.lock"),
        )
        .await
        {
            Ok(_) => panic!("altered process plugin unexpectedly enabled direct exec"),
            Err(error) => error,
        };
        assert!(
            format!("{error:#}").contains("invalid capability registration"),
            "unexpected error: {error:#}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reload_refreshes_skill_plugin_instructions() {
        let cwd = tempfile::tempdir().unwrap();
        let state = tempfile::tempdir().unwrap();
        std::fs::create_dir(cwd.path().join(".git")).unwrap();
        let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let import_map = state.path().join("import_map.json");
        write_process_import_map(&import_map, &root);
        let openai = serde_json::to_string(&format!(
            "file://{}",
            root.join("plugins/openai/plugin.js").display()
        ))
        .unwrap();
        let skills = serde_json::to_string(&format!(
            "file://{}",
            root.join("plugins/skills/plugin.js").display()
        ))
        .unwrap();
        let config = state.path().join("config.js");
        std::fs::write(
            &config,
            format!(
                "import openai from {openai}; import skills from {skills}; \
                 export default {{plugins:[openai(), skills()]}};"
            ),
        )
        .unwrap();
        let skill = state.path().join("skills/live");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: live\ndescription: first version\n---\n",
        )
        .unwrap();
        let host = PluginHost::start(
            &root.join("js/host.js"),
            &config,
            cwd.path(),
            state.path(),
            &import_map,
            &state.path().join("deno.lock"),
        )
        .await
        .unwrap();
        assert!(
            host.registry()
                .instructions
                .join("\n")
                .contains("first version")
        );

        std::fs::write(
            skill.join("SKILL.md"),
            "---\nname: live\ndescription: second version\n---\n",
        )
        .unwrap();
        let registry: Registry = serde_json::from_value(
            host.request("reload", serde_json::json!({}), &CancellationToken::new())
                .await
                .unwrap(),
        )
        .unwrap();
        let instructions = registry.instructions.join("\n");
        assert!(instructions.contains("second version"));
        assert!(!instructions.contains("first version"));

        std::fs::remove_dir_all(skill).unwrap();
        let registry: Registry = serde_json::from_value(
            host.request("reload", serde_json::json!({}), &CancellationToken::new())
                .await
                .unwrap(),
        )
        .unwrap();
        assert!(registry.instructions.join("\n").contains("None discovered"));
    }
}
