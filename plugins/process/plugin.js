async function drain(stream, field, result, emit) {
  const reader = stream.getReader();
  const decoder = new TextDecoder();
  try {
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      const text = decoder.decode(value, { stream: true });
      if (text) {
        result[field] += text;
        emit(field, text);
      }
    }
    const text = decoder.decode();
    if (text) {
      result[field] += text;
      emit(field, text);
    }
  } finally {
    reader.releaseLock();
  }
}

const bundledProcessPlugins = new WeakMap();
const weakMapGet = WeakMap.prototype.get;
const weakMapSet = WeakMap.prototype.set;
const reflectApply = Reflect.apply;
const objectFreeze = Object.freeze;
const objectIsFrozen = Object.isFrozen;

export function isBundledProcessPlugin(plugin) {
  const provenance = reflectApply(weakMapGet, bundledProcessPlugins, [plugin]);
  return provenance !== undefined &&
    plugin.name === "process" &&
    plugin.capabilities === provenance.capabilities &&
    plugin.capabilities.length === 1 &&
    plugin.capabilities[0] === provenance.capability &&
    provenance.capability.name === "process.exec" &&
    provenance.capability.run === provenance.run &&
    reflectApply(objectIsFrozen, Object, [provenance.capability]) &&
    reflectApply(objectIsFrozen, Object, [provenance.capabilities]) &&
    reflectApply(objectIsFrozen, Object, [plugin]);
}

const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function signal(pid, name) {
  try {
    Deno.kill(pid, name);
    return true;
  } catch {
    // Races with normal completion are expected.
    return false;
  }
}

async function terminateGroup(child, groupReady, signalLeader) {
  // The supervisor reports the job-control process group before waiting. It
  // remains a valid target when the command shell exits before a descendant.
  const group = await groupReady;
  const groupSignalled = group !== null && signal(-group, "SIGTERM");
  const leaderSignalled = signalLeader && signal(child.pid, "SIGTERM");
  if (!groupSignalled && !leaderSignalled) return;
  await delay(300);
  if (group !== null) signal(-group, "SIGKILL");
  if (signalLeader) signal(child.pid, "SIGKILL");
}

async function validateShell(shell) {
  const candidates = shell.includes("/")
    ? [shell]
    : (Deno.env.get("PATH") ?? "").split(":").map((directory) =>
      `${directory || "."}/${shell}`
    );
  for (const candidate of candidates) {
    try {
      const info = await Deno.stat(candidate);
      if (
        info.isFile &&
        (info.mode === null || (info.mode & 0o111) !== 0)
      ) return;
    } catch (error) {
      if (!(error instanceof Deno.errors.NotFound)) throw error;
    }
  }
  throw new Error(`configured shell is not executable: ${shell}`);
}

export async function execute(command, stdin, context) {
  const shell = Deno.env.get("SHELL") || "/bin/sh";
  await validateShell(shell);
  const marker = `\x1ephi-pgid:${crypto.randomUUID()}:`;
  const supervisor = [
    "set -m",
    "group=",
    `trap '[ -z "$group" ] || kill -TERM -- "-$group" 2>/dev/null' TERM INT HUP`,
    '"$1" -lc "$2" &',
    "group=$!",
    "set +m",
    String.raw`printf '%s%s\036\n' "$3" "$group" >&2`,
    'wait "$group"',
  ].join("\n");
  const child = new Deno.Command("/bin/sh", {
    cwd: context.cwd,
    args: ["-c", supervisor, "phi-process-supervisor", shell, command, marker],
    stdin: stdin === undefined ? "null" : "piped",
    stdout: "piped",
    stderr: "piped",
  }).spawn();
  let resolveAbort;
  const aborted = new Promise((resolve) => resolveAbort = resolve);
  const abort = () => resolveAbort();
  context.signal.addEventListener("abort", abort, { once: true });
  if (context.signal.aborted) abort();
  const result = { stdout: "", stderr: "" };
  let resolveGroup;
  const groupReady = new Promise((resolve) => resolveGroup = resolve);
  let pendingStderr = "";
  let groupReported = false;
  const stderrResult = { stderr: "" };
  const emitStderr = (text) => {
    result.stderr += text;
    context.emit("stderr", text);
  };
  const drainStderr = drain(
    child.stderr,
    "stderr",
    stderrResult,
    (_field, text) => {
      if (groupReported) {
        emitStderr(text);
        return;
      }
      pendingStderr += text;
      const start = pendingStderr.indexOf(marker);
      if (start < 0) return;
      const end = pendingStderr.indexOf("\x1e\n", start + marker.length);
      if (end < 0) return;
      const group = Number(pendingStderr.slice(start + marker.length, end));
      const visible = pendingStderr.slice(0, start) +
        pendingStderr.slice(end + 2);
      pendingStderr = "";
      groupReported = true;
      resolveGroup(Number.isSafeInteger(group) && group > 0 ? group : null);
      if (visible) emitStderr(visible);
    },
  ).finally(() => {
    if (pendingStderr) emitStderr(pendingStderr);
    resolveGroup(null);
  });
  const input = stdin === undefined ? Promise.resolve() : (async () => {
    const writer = child.stdin.getWriter();
    try {
      await writer.write(new TextEncoder().encode(stdin));
    } finally {
      await writer.close();
    }
  })();
  const status = child.status;
  let cleanup;
  const cleanUpGroup = (signalLeader) =>
    cleanup ??= terminateGroup(child, groupReady, signalLeader);
  const leaderStatus = status.then((value) => {
    // The supervisor has reaped the original command leader. Start cleaning
    // its owned group now: descendants may still hold the output pipes open.
    void cleanUpGroup(false);
    return value;
  });
  const completion = Promise.allSettled([
    status,
    input,
    drain(child.stdout, "stdout", result, context.emit),
    drainStderr,
  ]);
  let settled;
  try {
    const wasAborted = await Promise.race([
      leaderStatus.then(() => false),
      aborted.then(() => true),
    ]);
    if (wasAborted || context.signal.aborted) {
      await cleanUpGroup(true);
      // Group SIGKILL closes inherited pipes; completion reaps the supervisor
      // and settles every stream and stdin operation.
      await completion;
      context.signal.throwIfAborted();
    }
    const terminal = Promise.all([cleanUpGroup(false), completion]);
    const abortedWhileCleaning = await Promise.race([
      terminal.then(() => false),
      aborted.then(() => true),
    ]);
    if (abortedWhileCleaning || context.signal.aborted) {
      await cleanUpGroup(true);
      await terminal;
      context.signal.throwIfAborted();
    }
    [, settled] = await terminal;
    const failure = settled.find((entry) => entry.status === "rejected");
    if (failure) throw failure.reason;
    context.signal.throwIfAborted();
  } finally {
    context.signal.removeEventListener("abort", abort);
  }
  return {
    success: settled[0].value.success,
    exitCode: settled[0].value.code,
    stdout: result.stdout,
    stderr: result.stderr,
  };
}

export default function processPlugin() {
  const capability = {
    // Namespaced only in the internal registry; bootstrap exposes exec().
    name: "process.exec",
    signature: "exec({ command, stdin?, label? })",
    description:
      "Run a shell command to completion. Optional label is local observability metadata.",
    returns: "{ success, exitCode, stdout, stderr }.",
    errors:
      "Fails when arguments are invalid, the shell cannot start, or the computation is cancelled.",
    async run({ command, stdin, label: _label }, context) {
      if (typeof command !== "string" || command.length === 0) {
        throw new Error("command must be a non-empty string");
      }
      if (stdin !== undefined && typeof stdin !== "string") {
        throw new Error("stdin must be a string");
      }
      return await execute(command, stdin, context);
    },
  };
  const run = capability.run;
  reflectApply(objectFreeze, Object, [capability]);
  const capabilities = reflectApply(objectFreeze, Object, [[capability]]);
  const plugin = reflectApply(objectFreeze, Object, [{
    name: "process",
    capabilities,
  }]);
  const provenance = reflectApply(objectFreeze, Object, [{
    capabilities,
    capability,
    run,
  }]);
  reflectApply(weakMapSet, bundledProcessPlugins, [plugin, provenance]);
  return plugin;
}
