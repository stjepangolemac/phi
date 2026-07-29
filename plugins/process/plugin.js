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

async function execute(command, stdin, context) {
  const shell = Deno.env.get("SHELL") || "/bin/sh";
  const child = new Deno.Command(shell, {
    cwd: context.cwd,
    args: ["-lc", command],
    stdin: stdin === undefined ? "null" : "piped",
    stdout: "piped",
    stderr: "piped",
  }).spawn();
  const terminateTree = async (pid) => {
    try {
      const listed = await new Deno.Command("pgrep", {
        args: ["-P", String(pid)],
        stdout: "piped",
        stderr: "null",
      }).output();
      const children = new TextDecoder().decode(listed.stdout).trim()
        .split("\n").filter(Boolean).map(Number).filter(Number.isSafeInteger);
      await Promise.all(children.map(terminateTree));
    } catch {
      // The process may already have exited, or pgrep may be unavailable.
    }
    try {
      Deno.kill(pid, "SIGTERM");
    } catch {
      // Races with normal completion are expected.
    }
  };
  const abort = () => void terminateTree(child.pid);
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
  let status;
  try {
    [status] = await Promise.all([
      child.status,
      input,
      drain(child.stdout, "stdout", result, context.emit),
      drain(child.stderr, "stderr", result, context.emit),
    ]);
    context.signal.throwIfAborted();
  } finally {
    context.signal.removeEventListener("abort", abort);
  }
  return {
    success: status.success,
    exitCode: status.code,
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
