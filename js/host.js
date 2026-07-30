import { isBundledProcessPlugin } from "phi:process";

const PROTOCOL_VERSION = 1;
const MAX_PLUGIN_INSTRUCTIONS_BYTES = 32 * 1024;
const MAX_TOTAL_INSTRUCTIONS_BYTES = 64 * 1024;
const MAX_AGENT_PROFILES = 64;
const MAX_AGENT_PROFILE_NAME_BYTES = 64;
const MAX_AGENT_PROFILE_DESCRIPTION_BYTES = 256;
const encoder = new TextEncoder();
const decoder = new TextDecoder();
const configPath = Deno.args[0];
const cwd = Deno.args[1];
const phiHome = Deno.args[2];
const controllers = new Map();
const reservedNamespaces = new Set([
  "Array",
  "BigInt",
  "Boolean",
  "Date",
  "Deno",
  "Error",
  "Function",
  "JSON",
  "Map",
  "Math",
  "Number",
  "Object",
  "Promise",
  "Proxy",
  "Reflect",
  "RegExp",
  "Set",
  "String",
  "Symbol",
  "WebAssembly",
  "console",
  "eval",
  "exec",
  "fetch",
  "globalThis",
  "agent",
  "phi",
  "process",
]);
let registry;

function write(message) {
  try {
    const bytes = encoder.encode(`${JSON.stringify(message)}\n`);
    let offset = 0;
    while (offset < bytes.byteLength) {
      offset += Deno.stdout.writeSync(bytes.subarray(offset));
    }
  } catch (error) {
    if (error instanceof Deno.errors.BrokenPipe) Deno.exit(0);
    throw error;
  }
}

for (const method of ["log", "info", "warn", "error", "debug"]) {
  console[method] = (...values) =>
    Deno.stderr.writeSync(
      encoder.encode(`[plugin] ${values.map(String).join(" ")}\n`),
    );
}

function assertString(value, label) {
  if (typeof value !== "string" || value.length === 0) {
    throw new Error(`${label} must be a non-empty string`);
  }
}

async function loadRegistry() {
  const url = new URL(
    `file://${configPath.startsWith("/") ? "" : "/"}${configPath}`,
  );
  url.searchParams.set("reload", crypto.randomUUID());
  const module = await import(url.href);
  const config = module.default;
  if (!config || typeof config !== "object" || !Array.isArray(config.plugins)) {
    throw new Error(
      "config.js must default-export an object with a plugins array",
    );
  }
  const plugins = [];
  for (const configured of config.plugins) {
    const plugin = typeof configured === "function"
      ? await configured({ cwd, phiHome, config })
      : await configured;
    if (!plugin || typeof plugin !== "object") {
      throw new Error("each configured plugin must produce an object");
    }
    assertString(plugin.name, "plugin name");
    plugins.push(plugin);
  }
  const capabilities = new Map();
  const providers = new Map();
  const models = new Map();
  const instructions = [];
  let instructionBytes = 0;
  let directExec = false;
  for (const plugin of plugins) {
    const bundledProcessPlugin = isBundledProcessPlugin(plugin);
    if (plugin.instructions !== undefined) {
      assertString(plugin.instructions, `${plugin.name} instructions`);
      const bytes = encoder.encode(plugin.instructions).byteLength;
      if (bytes > MAX_PLUGIN_INSTRUCTIONS_BYTES) {
        throw new Error(
          `${plugin.name} instructions exceed ${MAX_PLUGIN_INSTRUCTIONS_BYTES} bytes`,
        );
      }
      instructionBytes += bytes;
      if (instructionBytes > MAX_TOTAL_INSTRUCTIONS_BYTES) {
        throw new Error(
          `combined plugin instructions exceed ${MAX_TOTAL_INSTRUCTIONS_BYTES} bytes`,
        );
      }
      instructions.push(plugin.instructions);
    }
    for (const capability of plugin.capabilities ?? []) {
      for (
        const key of ["name", "signature", "description", "returns", "errors"]
      ) {
        assertString(capability[key], `${plugin.name} capability ${key}`);
      }
      const [namespace] = capability.name.split(".");
      if (
        !/^[A-Za-z_$][\w$]*\.[A-Za-z_$][\w$]*$/.test(capability.name) ||
        (reservedNamespaces.has(namespace) &&
          !(bundledProcessPlugin && capability.name === "process.exec")) ||
        typeof capability.run !== "function"
      ) {
        throw new Error(
          `${plugin.name} has an invalid capability registration`,
        );
      }
      if (capabilities.has(capability.name)) {
        throw new Error(`duplicate capability: ${capability.name}`);
      }
      capabilities.set(capability.name, capability);
      if (capability.name === "process.exec") directExec = true;
    }
    for (const provider of plugin.providers ?? []) {
      assertString(provider.name, `${plugin.name} provider name`);
      if (
        typeof provider.generate !== "function" || providers.has(provider.name)
      ) {
        throw new Error(`invalid or duplicate provider: ${provider.name}`);
      }
      providers.set(provider.name, provider);
    }
    for (const model of plugin.models ?? []) {
      for (const key of ["id", "label", "description", "provider"]) {
        assertString(model[key], `${plugin.name} model ${key}`);
      }
      if (!providers.has(model.provider) || models.has(model.id)) {
        throw new Error(`invalid or duplicate model: ${model.id}`);
      }
      models.set(model.id, model);
    }
  }
  const defaultModel = config.model ?? "gpt-5.6-luna";
  const selected = models.get(defaultModel);
  if (!selected) throw new Error(`unknown default model: ${defaultModel}`);
  const agentProfiles = config.agentProfiles ?? [];
  if (!Array.isArray(agentProfiles) || agentProfiles.length > MAX_AGENT_PROFILES) {
    throw new Error(
      `agentProfiles must be an array with at most ${MAX_AGENT_PROFILES} entries`,
    );
  }
  const profileNames = new Set();
  for (const profile of agentProfiles) {
    if (!profile || typeof profile !== "object" || Array.isArray(profile)) {
      throw new Error("each agent profile must be an object");
    }
    for (const key of [
      "name",
      "description",
      "model",
      "reasoning",
      "serviceTier",
    ]) {
      assertString(profile[key], `agent profile ${key}`);
    }
    const profileKeys = Object.keys(profile);
    if (
      profileKeys.length !== 5 ||
      profileKeys.some((key) =>
        !["name", "description", "model", "reasoning", "serviceTier"].includes(
          key,
        )
      )
    ) {
      throw new Error("agent profile has unknown or missing fields");
    }
    if (
      encoder.encode(profile.name).byteLength > MAX_AGENT_PROFILE_NAME_BYTES ||
      encoder.encode(profile.description).byteLength >
        MAX_AGENT_PROFILE_DESCRIPTION_BYTES
    ) {
      throw new Error("agent profile name or description is too long");
    }
    if (
      profile.name !== profile.name.trim() ||
      profile.description !== profile.description.trim() ||
      /[\u0000-\u001f\u007f-\u009f\u2028\u2029]/u.test(profile.name) ||
      /[\u0000-\u001f\u007f-\u009f\u2028\u2029]/u.test(profile.description)
    ) {
      throw new Error("agent profile name and description must be single-line text");
    }
    if (profileNames.has(profile.name)) {
      throw new Error(`duplicate agent profile: ${profile.name}`);
    }
    profileNames.add(profile.name);
    const profileModel = models.get(profile.model);
    if (!profileModel) {
      throw new Error(
        `unknown model in agent profile ${profile.name}: ${profile.model}`,
      );
    }
    if (!profileModel.reasoning.includes(profile.reasoning)) {
      throw new Error(
        `unsupported reasoning in agent profile ${profile.name}: ${profile.reasoning}`,
      );
    }
    if (!profileModel.serviceTiers.includes(profile.serviceTier)) {
      throw new Error(
        `unsupported service tier in agent profile ${profile.name}: ${profile.serviceTier}`,
      );
    }
  }
  return {
    config,
    capabilities,
    providers,
    models,
    public: {
      protocolVersion: PROTOCOL_VERSION,
      defaultModel,
      defaultReasoning: config.reasoning ?? selected.defaultReasoning,
      defaultServiceTier: config.serviceTier ?? selected.defaultServiceTier,
      instructions,
      exposures: { directExec },
      capabilities: [...capabilities.values()].map(({ run: _, ...metadata }) =>
        metadata
      ),
      models: [...models.values()],
      agentProfiles: agentProfiles.map((profile) => ({
        name: profile.name,
        description: profile.description,
        model: profile.model,
        reasoning: profile.reasoning,
        serviceTier: profile.serviceTier,
      })),
    },
  };
}

async function dispatch(method, params, signal, emit) {
  if (method === "initialize") {
    if (params.protocolVersion !== PROTOCOL_VERSION) {
      throw new Error(
        `plugin protocol mismatch: core=${params.protocolVersion}, host=${PROTOCOL_VERSION}`,
      );
    }
    registry = await loadRegistry();
    return registry.public;
  }
  if (method === "reload") {
    registry = await loadRegistry();
    return registry.public;
  }
  if (!registry) throw new Error("plugin host is not initialized");
  if (method === "capability.call") {
    const capability = registry.capabilities.get(params.name);
    if (!capability) throw new Error(`unknown capability: ${params.name}`);
    const notify = (name, value) =>
      write({ type: "notification", name, value });
    return await capability.run(params.arguments ?? {}, {
      signal,
      emit,
      notify,
      cwd,
      phiHome,
      sessionId: params.context?.id,
      config: registry.config,
      models: registry.models,
    });
  }
  if (method === "provider.generate") {
    const model = registry.models.get(params.model);
    if (!model) throw new Error(`unknown model: ${params.model}`);
    const provider = registry.providers.get(model.provider);
    return await provider.generate(params, {
      signal,
      emit,
      cwd,
      phiHome,
      config: registry.config,
      model,
    });
  }
  throw new Error(`unknown plugin method: ${method}`);
}

async function handle(message) {
  if (message.version !== PROTOCOL_VERSION) {
    throw new Error(`unsupported plugin protocol version: ${message.version}`);
  }
  if (message.type === "cancel") {
    controllers.get(message.id)?.abort();
    return;
  }
  if (message.type !== "request") {
    throw new Error("invalid plugin host message");
  }
  const controller = new AbortController();
  controllers.set(message.id, controller);
  try {
    const emit = (name, value) =>
      write({ type: "event", id: message.id, name, value });
    const result = await dispatch(
      message.method,
      message.params ?? {},
      controller.signal,
      emit,
    );
    controller.signal.throwIfAborted();
    write({ type: "response", id: message.id, result: result ?? null });
  } catch (error) {
    write({
      type: "error",
      id: message.id,
      message: error instanceof Error ? error.message : String(error),
    });
  } finally {
    controllers.delete(message.id);
  }
}

let buffered = "";
for await (const chunk of Deno.stdin.readable) {
  buffered += decoder.decode(chunk, { stream: true });
  while (true) {
    const newline = buffered.indexOf("\n");
    if (newline < 0) break;
    const line = buffered.slice(0, newline).trim();
    buffered = buffered.slice(newline + 1);
    if (!line) continue;
    try {
      void handle(JSON.parse(line));
    } catch (error) {
      console.error(error);
    }
  }
}
