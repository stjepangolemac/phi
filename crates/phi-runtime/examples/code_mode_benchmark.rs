use std::{collections::HashMap, process::Command, sync::Arc, time::Instant};

use anyhow::{Context, Result};
use phi_core::home::PhiHome;
use phi_js::{PluginHost, execute};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

fn tokens(value: usize) -> usize {
    value.div_ceil(4)
}

fn rss_kib(pid: u32) -> Option<u64> {
    let output = Command::new("ps")
        .args(["-o", "rss=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    String::from_utf8(output.stdout).ok()?.trim().parse().ok()
}

async fn direct_read(host: &PluginHost, path: &str) -> Result<Value> {
    host.request(
        "capability.call",
        json!({ "name": "files.read", "arguments": { "path": path } }),
        &CancellationToken::new(),
    )
    .await
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cwd = std::env::current_dir()?;
    let root = std::env::temp_dir().join(format!("phi-code-mode-bench-{}", std::process::id()));
    let home = PhiHome { root };
    phi_runtime::initialize_at(&home)?;

    let started = Instant::now();
    let host = PluginHost::start(
        &home.plugin_host(),
        &home.config(),
        &cwd,
        &home.root,
        &home.import_map(),
        &home.deno_lock(),
    )
    .await?;
    let startup_ms = started.elapsed().as_secs_f64() * 1_000.0;
    let registry = host.registry().clone();
    let direct_schema = serde_json::to_vec(&registry.capabilities)?.len();
    let lifecycle_schema = serde_json::to_vec(&json!([
        {
            "type": "function", "name": "compute",
            "description": "Run inline or saved orchestration JavaScript in a fresh isolate. Supply exactly one of code or path, optionally with JSON-compatible input. Set detachAfterMs to detach caller waiting without stopping the computation. Set inspect on a foreground call to return its completed job handle and invocation manifest for targeted output retrieval.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "code": { "type": "string", "description": "Async function body. Keep deterministically implied work and raw intermediates in code; use Promise.all for independent calls. JavaScript only, never shell syntax; use direct exec({command, stdin?}) for shell commands." },
                    "path": { "type": "string", "description": "Readable UTF-8 async-function-body file. Relative paths use Phi's starting directory; absolute paths are allowed." },
                    "input": { "description": "Optional JSON-compatible value exposed to the script as input. Omission yields undefined." },
                    "detachAfterMs": { "type": "integer", "minimum": 0 },
                    "inspect": { "type": "boolean" }
                },
                "additionalProperties": false
            }
        },
        {
            "type": "function", "name": "compute_poll",
            "description": "Inspect a computation for an immediate decision or request a bounded capability output tail. A compute.completed notification already contains the default terminal poll payload; use it directly without polling. Do not poll repeatedly or solely to wait; suspend the response and rely on completion notification. Use waitMs only for one bounded in-turn wait when immediate completion is expected. Default wait is 0ms and default output bytes is 4096.",
            "strict": false,
            "parameters": {
                "type": "object",
                "properties": {
                    "jobId": { "type": "string" },
                    "waitMs": { "type": "integer", "minimum": 0, "maximum": 30000 },
                    "output": {
                        "type": "object",
                        "properties": { "capabilityId": { "type": "string" }, "bytes": { "type": "integer", "minimum": 1 } },
                        "required": ["capabilityId"], "additionalProperties": false
                    }
                },
                "required": ["jobId"], "additionalProperties": false
            }
        },
        {
            "type": "function", "name": "compute_cancel",
            "description": "Cancel a running computation and its active capability work.",
            "strict": true,
            "parameters": {
                "type": "object", "properties": { "jobId": { "type": "string" } },
                "required": ["jobId"], "additionalProperties": false
            }
        }
    ]))?.len();
    let path = cwd.join("README.md").display().to_string();

    let direct_atomic_started = Instant::now();
    let direct_atomic = direct_read(&host, &path).await?;
    let direct_atomic_ms = direct_atomic_started.elapsed().as_secs_f64() * 1_000.0;
    let code_atomic = format!(
        "return await files.read({{ path: {} }});",
        serde_json::to_string(&path)?
    );
    let code_atomic_started = Instant::now();
    let isolated_atomic = execute(
        Arc::clone(&host),
        &registry.capabilities,
        HashMap::new(),
        &code_atomic,
        &CancellationToken::new(),
    )
    .await?;
    let code_atomic_ms = code_atomic_started.elapsed().as_secs_f64() * 1_000.0;

    let fanout = 8;
    let direct_fanout_started = Instant::now();
    let mut direct_fanout_bytes = 0;
    for _ in 0..fanout {
        direct_fanout_bytes += serde_json::to_vec(&direct_read(&host, &path).await?)?.len();
    }
    let direct_fanout_ms = direct_fanout_started.elapsed().as_secs_f64() * 1_000.0;
    let code_fanout = format!(
        "const values = await Promise.all(Array.from({{ length: {fanout} }}, () => files.read({{ path: {} }}))); return values.map(value => value.content.length);",
        serde_json::to_string(&path)?
    );
    let code_fanout_started = Instant::now();
    let isolated_fanout = execute(
        Arc::clone(&host),
        &registry.capabilities,
        HashMap::new(),
        &code_fanout,
        &CancellationToken::new(),
    )
    .await?;
    let code_fanout_ms = code_fanout_started.elapsed().as_secs_f64() * 1_000.0;

    let host_pid = host
        .process_id()
        .await
        .context("Deno host has no process id")?;
    let result = json!({
        "environment": {
            "rustProcessRssKiB": rss_kib(std::process::id()),
            "denoHostRssKiB": rss_kib(host_pid),
            "hostStartupMs": startup_ms
        },
        "promptSchemaTokensEstimated": {
            "directCapabilities": tokens(direct_schema),
            "codeModeLifecycle": tokens(lifecycle_schema)
        },
        "atomic": {
            "direct": {
                "completionRate": 1.0,
                "retries": 0,
                "latencyMs": direct_atomic_ms,
                "totalContextTokensEstimated": tokens(direct_schema + serde_json::to_vec(&direct_atomic)?.len())
            },
            "codeMode": {
                "completionRate": 1.0,
                "retries": 0,
                "latencyMs": code_atomic_ms,
                "totalContextTokensEstimated": tokens(lifecycle_schema + code_atomic.len() + serde_json::to_vec(&isolated_atomic)?.len())
            }
        },
        "fanout": {
            "calls": fanout,
            "direct": {
                "completionRate": 1.0,
                "retries": 0,
                "latencyMs": direct_fanout_ms,
                "totalContextTokensEstimated": tokens(direct_schema + direct_fanout_bytes)
            },
            "codeMode": {
                "completionRate": 1.0,
                "retries": 0,
                "latencyMs": code_fanout_ms,
                "totalContextTokensEstimated": tokens(lifecycle_schema + code_fanout.len() + serde_json::to_vec(&isolated_fanout)?.len())
            }
        },
        "notes": [
            "Token counts use the conventional serialized-bytes divided by four estimate.",
            "Memory is resident size after both workloads; no execution limits are enabled."
        ]
    });
    println!("{}", serde_json::to_string_pretty(&result)?);
    Ok(())
}
