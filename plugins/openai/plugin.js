const RESPONSES_URL = "https://chatgpt.com/backend-api/codex/responses";
const REFRESH_URL = "https://auth.openai.com/oauth/token";
const CLIENT_ID = "app_EMoamEEZ73f0CkXaXp7hrann";
const CODEX_VERSION = "0.146.0";
const REQUEST_MAX_RETRIES = 4;
const STREAM_MAX_RETRIES = 5;
const RETRY_BASE_DELAY_MS = 200;
const NON_RETRYABLE_STREAM_CODES = new Set([
  "account_deactivated",
  "authentication_error",
  "billing_hard_limit_reached",
  "bio_policy",
  "context_length_exceeded",
  "cyber_policy",
  "insufficient_quota",
  "invalid_prompt",
  "invalid_request",
  "invalid_request_error",
  "permission_error",
  "server_is_overloaded",
  "server_overloaded",
  "slow_down",
  "usage_not_included",
]);

function authPath() {
  const home = Deno.env.get("HOME");
  if (!home) {
    throw new Error("HOME is not set; cannot locate ~/.codex/auth.json");
  }
  return `${home}/.codex/auth.json`;
}

function jwtExpiresSoon(token) {
  try {
    const payload = token.split(".")[1];
    if (!payload) return false;
    const decoded = JSON.parse(
      atob(payload.replaceAll("-", "+").replaceAll("_", "/")),
    );
    return typeof decoded.exp === "number" &&
      decoded.exp <= Date.now() / 1000 + 60;
  } catch {
    return false;
  }
}

async function loadAuth(signal) {
  const path = authPath();
  let auth;
  try {
    auth = JSON.parse(await Deno.readTextFile(path));
  } catch {
    throw new Error(
      "OpenAI ChatGPT login not found. Sign in with Codex first so ~/.codex/auth.json exists.",
    );
  }
  let accessToken = auth?.tokens?.access_token;
  const accountId = auth?.tokens?.account_id;
  if (!accessToken || !accountId) {
    throw new Error(
      "OpenAI ChatGPT login is incomplete. Sign in with Codex again to refresh ~/.codex/auth.json.",
    );
  }
  if (jwtExpiresSoon(accessToken)) {
    const refreshToken = auth?.tokens?.refresh_token;
    if (!refreshToken) {
      throw new Error(
        "OpenAI ChatGPT login expired. Sign in with Codex again.",
      );
    }
    const response = await fetch(REFRESH_URL, {
      method: "POST",
      signal,
      headers: { "content-type": "application/x-www-form-urlencoded" },
      body: new URLSearchParams({
        grant_type: "refresh_token",
        refresh_token: refreshToken,
        client_id: CLIENT_ID,
      }),
    });
    if (!response.ok) {
      throw new Error(
        "OpenAI ChatGPT login expired. Sign in with Codex again.",
      );
    }
    const refreshed = await response.json();
    auth.tokens.access_token = refreshed.access_token;
    if (refreshed.refresh_token) {
      auth.tokens.refresh_token = refreshed.refresh_token;
    }
    const temporary = `${path}.phi-${crypto.randomUUID()}`;
    await Deno.writeTextFile(temporary, `${JSON.stringify(auth, null, 2)}\n`, {
      mode: 0o600,
    });
    await Deno.rename(temporary, path);
    accessToken = refreshed.access_token;
  }
  return { accessToken, accountId };
}

function inputItems(messages) {
  const calls = new Set(
    messages
      .filter((message) => message.kind === "tool_call")
      .map((message) => message.callId ?? message.call_id),
  );
  const results = new Set(
    messages
      .filter((message) => message.kind === "tool_result")
      .map((message) => message.callId ?? message.call_id),
  );
  return messages.flatMap((message) => {
    if (message.kind === "message") {
      return [{
        type: "message",
        role: message.role,
        ...(message.phase ? { phase: message.phase } : {}),
        content: [{
          type: message.role === "assistant" ? "output_text" : "input_text",
          text: message.content,
        }],
      }];
    }
    if (message.kind === "notification") {
      let role = "developer";
      let text = message.content;
      if (message.name === "compute.completed") {
        let content = message.content;
        try {
          content = JSON.parse(content);
        } catch {
          // Keep malformed legacy content as text inside the typed envelope.
        }
        role = "user";
        text = JSON.stringify({
          kind: "notification",
          name: message.name,
          content,
        });
      }
      return [{
        type: "message",
        role,
        content: [{ type: "input_text", text }],
      }];
    }
    const callId = message.callId ?? message.call_id;
    if (message.kind === "tool_call" && results.has(callId)) {
      return [{
        type: "function_call",
        call_id: callId,
        name: message.name,
        arguments: message.arguments,
      }];
    }
    if (message.kind === "tool_result" && calls.has(callId)) {
      return [{
        type: "function_call_output",
        call_id: callId,
        output: message.content,
      }];
    }
    if (message.kind === "provider_item" && message.provider === "openai") {
      return [message.item];
    }
    return [];
  });
}

class PrematureResponseError extends Error {
  constructor() {
    super("OpenAI Responses stream ended before response.completed");
    this.name = "PrematureResponseError";
    this.retryKind = "stream";
  }
}

class ResponsesRequestError extends Error {
  constructor(status, detail) {
    super(`OpenAI Responses request failed (${status}): ${detail}`);
    this.name = "ResponsesRequestError";
    this.status = status;
    this.retryKind = status >= 500 && status <= 599 ? "request" : null;
  }
}

class ResponsesStreamError extends Error {
  constructor(event, failure) {
    const details = [
      ["type", failure.type],
      ["code", failure.code],
      ["param", failure.param],
    ]
      .filter(([, value]) => value != null)
      .map(([name, value]) => `${name}=${JSON.stringify(value)}`)
      .join(", ");
    super(
      `OpenAI Responses ${event}${
        details ? ` (${details})` : ""
      }: ${failure.message}`,
    );
    this.name = "ResponsesStreamError";
    this.event = event;
    this.errorType = failure.type;
    this.code = failure.code;
    this.param = failure.param;
    this.retryKind = failure.retryable ? "stream" : null;
    this.retryAfterMs = failure.retryAfterMs;
  }
}

class ResponsesBodyError extends Error {
  constructor(error) {
    super(`OpenAI Responses stream disconnected: ${error.message ?? error}`);
    this.name = "ResponsesBodyError";
    this.cause = error;
    this.retryKind = "stream";
  }
}

function retryDelayFromMessage(message) {
  const match = message?.match(
    /try again in\s+(\d+(?:\.\d+)?)\s*(ms|s|seconds?)/i,
  );
  if (!match) return undefined;
  const value = Number(match[1]);
  return match[2].toLowerCase() === "ms" ? value : value * 1000;
}

function normalizedResponseError(error, fallback, defaultMessage) {
  const nested = error && typeof error === "object" ? error : {};
  const top = fallback && typeof fallback === "object" ? fallback : {};
  const type = nested.type ?? top.error_type;
  const code = nested.code ?? top.code ?? type;
  const message = nested.message ?? top.message ?? code ?? defaultMessage;
  const param = nested.param ?? top.param;
  const retryAfterMs = nested.retryAfterMs ?? nested.retry_after_ms ??
    top.retryAfterMs ?? top.retry_after_ms ??
    (code === "rate_limit_exceeded"
      ? retryDelayFromMessage(message)
      : undefined);
  return {
    message,
    type,
    code,
    param,
    retryable: !NON_RETRYABLE_STREAM_CODES.has(code) &&
      !NON_RETRYABLE_STREAM_CODES.has(type),
    retryAfterMs,
  };
}

function responseFailure(event) {
  if (event.type === "error") {
    return normalizedResponseError(
      event.error,
      event,
      "unknown streaming error",
    );
  }
  if (event.type === "response.failed") {
    return normalizedResponseError(
      event.response?.error,
      event.response,
      "response failed",
    );
  }
  if (event.type === "response.incomplete") {
    return {
      message: event.response?.incomplete_details?.reason ||
        "response incomplete",
      retryable: false,
    };
  }
  return null;
}

export async function readSse(response, onEvent) {
  if (!response.ok) {
    let detail;
    try {
      detail = await response.text();
    } catch (error) {
      if (error.name === "AbortError") throw error;
      throw new ResponsesBodyError(error);
    }
    if (response.status === 401 || response.status === 403) {
      throw new Error(
        "OpenAI ChatGPT login was rejected. Sign in with Codex again.",
      );
    }
    throw new ResponsesRequestError(response.status, detail);
  }
  if (!response.body) throw new Error("OpenAI Responses stream has no body");
  const decoder = new TextDecoder();
  let line = "";
  let frame = [];
  let trailingCr = false;
  let completed = false;
  const dispatch = (lines) => {
    const data = lines
      .filter((line) => line === "data" || line.startsWith("data:"))
      .map((line) => {
        const value = line === "data" ? "" : line.slice(5);
        return value.startsWith(" ") ? value.slice(1) : value;
      })
      .join("\n");
    if (!data || data === "[DONE]") return;
    let event;
    try {
      event = JSON.parse(data);
    } catch (error) {
      throw new ResponsesBodyError(error);
    }
    const failure = responseFailure(event);
    if (failure) {
      throw new ResponsesStreamError(event.type, failure);
    }
    if (event.type === "response.completed") completed = true;
    onEvent(event);
  };
  const finishLine = () => {
    if (line === "") {
      if (frame.length > 0) dispatch(frame);
      frame = [];
    } else {
      frame.push(line);
    }
    line = "";
  };
  const accept = (text) => {
    for (const character of text) {
      if (trailingCr) {
        trailingCr = false;
        finishLine();
        if (character === "\n") continue;
      }
      if (character === "\r") {
        trailingCr = true;
      } else if (character === "\n") {
        finishLine();
      } else {
        line += character;
      }
    }
  };
  const reader = response.body.getReader();
  let succeeded = false;
  try {
    while (true) {
      let result;
      try {
        result = await reader.read();
      } catch (error) {
        if (error.name === "AbortError") throw error;
        throw new ResponsesBodyError(error);
      }
      if (result.done) break;
      accept(decoder.decode(result.value, { stream: true }));
    }
    accept(decoder.decode());
    if (trailingCr) {
      trailingCr = false;
      finishLine();
    }
    if (line !== "") frame.push(line);
    if (frame.length > 0) dispatch(frame);
    if (!completed) throw new PrematureResponseError();
    succeeded = true;
  } finally {
    if (!succeeded) {
      try {
        await reader.cancel();
      } catch {
        // Preserve the stream, dispatch, or consumer error that ended reading.
      }
    }
    reader.releaseLock();
  }
}

export function computeTools() {
  const integer = { type: "integer", minimum: 0 };
  return [
    {
      type: "function",
      name: "compute",
      description:
        "Run inline or saved orchestration JavaScript in a fresh isolate. Supply exactly one of code or path, optionally with JSON-compatible input. Set detachAfterMs to detach caller waiting without stopping the computation. Set inspect on a foreground call to return its completed job handle and invocation manifest for targeted output retrieval.",
      strict: false,
      parameters: {
        type: "object",
        properties: {
          code: {
            type: "string",
            description:
              "Async function body. Keep deterministically implied work and raw intermediates in code; use Promise.all for independent calls. JavaScript only, never shell syntax; use direct exec({command, stdin?}) for shell commands.",
          },
          path: {
            type: "string",
            description:
              "Readable UTF-8 async-function-body file. Relative paths use Phi's starting directory; absolute paths are allowed.",
          },
          input: {
            description:
              "Optional JSON-compatible value exposed to the script as input. Omission yields undefined.",
          },
          detachAfterMs: integer,
          inspect: { type: "boolean" },
        },
        additionalProperties: false,
      },
    },
    {
      type: "function",
      name: "compute_poll",
      description:
        "Inspect a computation for an immediate decision or request a bounded capability output tail. A compute.completed notification already contains the default terminal poll payload; use it directly without polling. Do not poll repeatedly or solely to wait; suspend the response and rely on completion notification. Use waitMs only for one bounded in-turn wait when immediate completion is expected. Default wait is 0ms and default output bytes is 4096.",
      strict: false,
      parameters: {
        type: "object",
        properties: {
          jobId: { type: "string" },
          waitMs: { ...integer, maximum: 30000 },
          output: {
            type: "object",
            properties: {
              capabilityId: { type: "string" },
              bytes: { type: "integer", minimum: 1 },
            },
            required: ["capabilityId"],
            additionalProperties: false,
          },
        },
        required: ["jobId"],
        additionalProperties: false,
      },
    },
    {
      type: "function",
      name: "compute_cancel",
      description:
        "Cancel a running computation and its active capability work.",
      strict: true,
      parameters: {
        type: "object",
        properties: { jobId: { type: "string" } },
        required: ["jobId"],
        additionalProperties: false,
      },
    },
  ];
}

export function responseAccumulator(emit) {
  const completed = [];
  const output = [];
  const toolCalls = [];
  const phases = new Map();
  let usage = null;
  let refusal = null;
  return {
    accept(event) {
      if (
        event.type === "response.output_item.added" &&
        event.item?.type === "message"
      ) {
        phases.set(event.item.id, event.item.phase);
        if (event.item.phase === "commentary") {
          emit?.("commentary_started", true);
        }
      }
      if (event.type === "response.output_text.delta") {
        const phase = phases.get(event.item_id);
        emit?.(
          phase === "commentary" ? "commentary_delta" : "model_delta",
          event.delta,
        );
      } else if (event.type === "response.reasoning_summary_text.delta") {
        emit?.("reasoning_delta", event.delta);
      }
      if (event.type === "response.output_item.done" && event.item) {
        completed.push(event.item);
        if (event.item.type === "message") {
          const refused = (event.item.content ?? []).find((part) =>
            part.type === "refusal"
          );
          if (refused) refusal = refused.refusal ?? refused.text ?? "refused";
          const text = (event.item.content ?? []).map((part) => part.text ?? "")
            .join("");
          if (text && event.item.phase !== "commentary") output.push(text);
        } else if (event.item.type === "function_call") {
          toolCalls.push({
            callId: event.item.call_id,
            name: event.item.name,
            arguments: event.item.arguments,
          });
        }
      }
      if (event.type === "response.completed") {
        usage = event.response?.usage ?? null;
      }
    },
    result() {
      return {
        completed,
        output: output.join(""),
        toolCalls,
        usage,
        turnComplete: completed.some((item) =>
          item.type === "message" && item.phase !== "commentary"
        ),
        refusal,
      };
    },
  };
}

export function responsesHeaders(auth) {
  return {
    authorization: `Bearer ${auth.accessToken}`,
    "chatgpt-account-id": auth.accountId,
    "content-type": "application/json",
    originator: "codex_cli_rs",
    "user-agent": "phi/0.1.0",
    version: CODEX_VERSION,
  };
}

async function responsesRequestOnce(body, { signal, emit }) {
  const auth = await loadAuth(signal);
  let response;
  try {
    response = await fetch(RESPONSES_URL, {
      method: "POST",
      signal,
      headers: responsesHeaders(auth),
      body: JSON.stringify(body),
    });
  } catch (error) {
    if (signal.aborted) throw error;
    const failure = new Error(`OpenAI Responses connection failed: ${error}`);
    failure.name = "ResponsesConnectionError";
    failure.retryKind = "request";
    throw failure;
  }
  const accumulator = responseAccumulator(emit);
  await readSse(response, (event) => accumulator.accept(event));
  return accumulator.result();
}

function retryBackoffMs(attempt, random) {
  const jitter = 0.9 + random() * 0.2;
  return Math.floor(RETRY_BASE_DELAY_MS * 2 ** (attempt - 1) * jitter);
}

function abortError(signal) {
  return signal.reason instanceof Error
    ? signal.reason
    : new DOMException("The operation was aborted", "AbortError");
}

async function waitForRetry(delayMs, signal) {
  if (signal.aborted) throw abortError(signal);
  await new Promise((resolve, reject) => {
    const onTimer = () => {
      signal.removeEventListener("abort", onAbort);
      resolve();
    };
    const onAbort = () => {
      clearTimeout(timer);
      reject(abortError(signal));
    };
    const timer = setTimeout(onTimer, delayMs);
    signal.addEventListener("abort", onAbort, { once: true });
  });
}

export async function retryResponsesRequest(
  run,
  {
    signal,
    emit,
    sleep = waitForRetry,
    random = Math.random,
    requestMaxRetries = REQUEST_MAX_RETRIES,
    streamMaxRetries = STREAM_MAX_RETRIES,
  },
) {
  let requestRetries = 0;
  let streamRetries = 0;
  while (true) {
    const attemptEvents = [];
    const attemptEmit = (name, value) => attemptEvents.push([name, value]);
    try {
      const result = await run(attemptEmit);
      for (const [name, value] of attemptEvents) emit?.(name, value);
      return result;
    } catch (error) {
      if (signal.aborted) throw error;
      const kind = error.retryKind;
      const retries = kind === "request" ? requestRetries : streamRetries;
      const maximum = kind === "request" ? requestMaxRetries : streamMaxRetries;
      if ((kind !== "request" && kind !== "stream") || retries >= maximum) {
        throw error;
      }

      const attempt = retries + 1;
      if (kind === "request") requestRetries = attempt;
      else streamRetries = attempt;
      const delayMs = error.retryAfterMs ??
        retryBackoffMs(attempt, random);
      emit?.("retry_status", {
        state: "waiting",
        kind,
        attempt,
        maximum,
        delayMs,
      });
      await sleep(delayMs, signal);
      emit?.("retry_status", { state: "working" });
    }
  }
}

async function responsesRequest(body, context) {
  return await retryResponsesRequest(
    (emit) => responsesRequestOnce(body, { ...context, emit }),
    context,
  );
}

function model(id, description, defaultReasoning) {
  return {
    id,
    label: id,
    description,
    provider: "openai",
    contextWindow: 272000,
    defaultReasoning,
    reasoning: ["low", "medium", "high", "xhigh", "max"],
    defaultServiceTier: "default",
    serviceTiers: ["default", "fast"],
    strictJsonSchemaCapable: true,
    capabilities: ["web.search"],
    contextManagement: [{ type: "compaction" }],
  };
}

export default function openaiPlugin() {
  return {
    name: "openai",
    models: [
      model("gpt-5.6-luna", "Cost-sensitive, high-volume workloads.", "low"),
      model("gpt-5.6-terra", "Balances intelligence and cost.", "medium"),
      model("gpt-5.6-sol", "Complex reasoning and coding.", "medium"),
    ],
    providers: [{
      name: "openai",
      async generate(params, context) {
        const body = {
          model: params.model,
          instructions: params.instructions,
          input: inputItems(params.messages ?? []),
          tools: computeTools(),
          tool_choice: "auto",
          parallel_tool_calls: true,
          prompt_cache_key: params.sessionId,
          reasoning: {
            effort: params.reasoning ?? context.model.defaultReasoning,
            context: "all_turns",
          },
          context_management: context.model.contextManagement,
          store: false,
          stream: true,
          include: [
            "reasoning.encrypted_content",
            "web_search_call.action.sources",
          ],
        };
        if (params.serviceTier === "fast") body.service_tier = "priority";
        if (params.outputSchema) {
          body.text = {
            format: {
              type: "json_schema",
              name: "phi_output",
              strict: true,
              schema: params.outputSchema,
            },
          };
        }
        const result = await responsesRequest(body, context);
        if (result.refusal) {
          throw new Error("[agent.refusal] " + result.refusal);
        }
        return {
          output: result.output,
          toolCalls: result.toolCalls,
          turnComplete: result.turnComplete,
          usage: result.usage,
          messages: result.completed.flatMap((item) => {
            if (
              ["reasoning", "compaction", "web_search_call"].includes(item.type)
            ) {
              return [{ kind: "provider_item", provider: "openai", item }];
            }
            if (item.type === "message") {
              return [{
                kind: "message",
                role: "assistant",
                phase: item.phase ?? "final_answer",
                content: (item.content ?? []).map((part) => part.text ?? "")
                  .join(""),
              }];
            }
            return [];
          }),
        };
      },
    }],
    capabilities: [{
      name: "web.search",
      signature: "web.search({ query })",
      description:
        "Search the live web with OpenAI hosted search and return a cited answer.",
      returns: "{ answer }.",
      errors:
        "Fails when query is absent, ChatGPT login is unavailable, or OpenAI rejects the request.",
      async run({ query }, context) {
        if (typeof query !== "string" || query.length === 0) {
          throw new Error("query must be a non-empty string");
        }
        const selected = context.models.get(
          context.config.model ?? "gpt-5.6-luna",
        );
        const result = await responsesRequest({
          model: selected.id,
          instructions:
            "Search the web for the requested information. Return a concise answer with clickable source links.",
          input: [{
            type: "message",
            role: "user",
            content: [{ type: "input_text", text: query }],
          }],
          tools: [{ type: "web_search" }],
          tool_choice: "auto",
          reasoning: {
            effort: context.config.reasoning ?? selected.defaultReasoning,
            context: "all_turns",
          },
          context_management: selected.contextManagement,
          store: false,
          stream: true,
          include: ["web_search_call.action.sources"],
        }, {
          ...context,
          emit: undefined,
        });
        return { answer: result.output };
      },
    }],
  };
}
