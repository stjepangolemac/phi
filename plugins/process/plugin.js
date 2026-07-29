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

const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

async function directChildren(pid) {
  try {
    const listed = await new Deno.Command("pgrep", {
      args: ["-P", String(pid)],
      stdout: "piped",
      stderr: "null",
    }).output();
    return new TextDecoder().decode(listed.stdout).trim().split("\n")
      .filter(Boolean).map(Number).filter(Number.isSafeInteger);
  } catch {
    // The process may already have exited, or pgrep may be unavailable.
    return [];
  }
}

async function descendants(
  pid,
  found = new Set(),
  deadline = Date.now() + 200,
) {
  if (found.size >= 4096 || Date.now() >= deadline) return found;
  for (const child of await directChildren(pid)) {
    if (found.has(child) || found.size >= 4096 || Date.now() >= deadline) break;
    found.add(child);
    await descendants(child, found, deadline);
  }
  return found;
}

function signalAll(pids, signal) {
  for (const pid of pids) {
    try {
      Deno.kill(pid, signal);
    } catch {
      // Races with normal completion are expected.
    }
  }
}

async function terminateTree(pid) {
  const found = await descendants(pid);
  signalAll([...found].reverse(), "SIGTERM");
  signalAll([pid], "SIGTERM");
  await delay(300);
  // A TERM-resistant parent can create another child during the grace period.
  await descendants(pid, found);
  signalAll([...found].reverse(), "SIGKILL");
  signalAll([pid], "SIGKILL");
}

export async function execute(command, stdin, context) {
  const shell = Deno.env.get("SHELL") || "/bin/sh";
  const child = new Deno.Command(shell, {
    cwd: context.cwd,
    args: ["-lc", command],
    stdin: stdin === undefined ? "null" : "piped",
    stdout: "piped",
    stderr: "piped",
  }).spawn();
  let resolveAbort;
  const aborted = new Promise((resolve) => resolveAbort = resolve);
  const abort = () => resolveAbort();
  context.signal.addEventListener("abort", abort, { once: true });
  const result = { stdout: "", stderr: "" };
  const input = stdin === undefined ? Promise.resolve() : (async () => {
    const writer = child.stdin.getWriter();
    try {
      await writer.write(new TextEncoder().encode(stdin));
    } finally {
      await writer.close();
    }
  })();
  const status = child.status;
  const completion = Promise.allSettled([
    status,
    input,
    drain(child.stdout, "stdout", result, context.emit),
    drain(child.stderr, "stderr", result, context.emit),
  ]);
  let settled;
  try {
    const wasAborted = await Promise.race([
      completion.then(() => false),
      aborted.then(() => true),
    ]);
    if (wasAborted || context.signal.aborted) {
      await terminateTree(child.pid);
      // SIGKILL closes the pipes and makes child.status reap the shell. Keep a
      // final bound so cancellation cannot wedge the plugin host indefinitely.
      await Promise.race([completion, delay(1500)]);
      context.signal.throwIfAborted();
    }
    settled = await completion;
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
  return {
    name: "process",
    capabilities: [{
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
    }],
  };
}
