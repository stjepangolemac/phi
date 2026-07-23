const jobs = new Map();

function cursor(job) {
  return { stdout: job.stdout.length, stderr: job.stderr.length };
}

function outputSince(job, requested = {}) {
  const stdout = requested?.stdout ?? 0;
  const stderr = requested?.stderr ?? 0;
  for (const [name, value, length] of [
    ["cursor.stdout", stdout, job.stdout.length],
    ["cursor.stderr", stderr, job.stderr.length],
  ]) {
    if (!Number.isSafeInteger(value) || value < 0 || value > length) {
      throw new Error(name + " must be an integer between 0 and " + length);
    }
  }
  return {
    stdout: job.stdout.slice(stdout),
    stderr: job.stderr.slice(stderr),
    cursor: cursor(job),
  };
}

async function drain(stream, job, field) {
  const reader = stream.getReader();
  const text = new TextDecoder();
  try {
    while (true) {
      const { value, done } = await reader.read();
      if (done) break;
      job[field] += text.decode(value, { stream: true });
    }
    job[field] += text.decode();
  } finally {
    reader.releaseLock();
  }
}

function result(job, requested) {
  return {
    jobId: job.id,
    status: job.status,
    ...(job.status === "completed"
      ? { success: job.success, exitCode: job.exitCode }
      : {}),
    ...outputSince(job, requested),
  };
}

function requireJob(jobId) {
  if (typeof jobId !== "string" || jobId.length === 0) {
    throw new Error("jobId must be a non-empty string");
  }
  const job = jobs.get(jobId);
  if (!job) throw new Error("unknown process job: " + jobId);
  return job;
}

async function spawn(command, backgroundAfterMs, context) {
  const shell = Deno.env.get("SHELL") || "/bin/sh";
  const child = new Deno.Command(shell, {
    cwd: context.cwd,
    args: ["-lc", command],
    stdout: "piped",
    stderr: "piped",
    signal: context.signal,
  }).spawn();
  const job = {
    id: "job-" + crypto.randomUUID(),
    command,
    sessionId: context.sessionId,
    child,
    stdout: "",
    stderr: "",
    status: "running",
    success: undefined,
    exitCode: undefined,
    backgrounded: false,
  };
  jobs.set(job.id, job);
  const readers = Promise.all([
    drain(child.stdout, job, "stdout"),
    drain(child.stderr, job, "stderr"),
  ]);
  job.completion = (async () => {
    const status = await child.status;
    await readers;
    job.status = "completed";
    job.success = status.success;
    job.exitCode = status.code;
    if (job.backgrounded) {
      context.notify("process.completed", {
        sessionId: job.sessionId,
        jobId: job.id,
        command: job.command,
        success: job.success,
        exitCode: job.exitCode,
      });
    }
    return job;
  })();

  if (backgroundAfterMs > 0) {
    const winner = await Promise.race([
      job.completion.then(() => "completed"),
      new Promise((resolve) => setTimeout(() => resolve("background"), backgroundAfterMs)),
    ]);
    if (winner === "completed") {
      const completed = result(job, {});
      jobs.delete(job.id);
      return completed;
    }
  }

  job.backgrounded = true;
  context.notify("process.backgrounded", {
    sessionId: job.sessionId,
    jobId: job.id,
    command: job.command,
  });
  if (job.status === "completed") {
    context.notify("process.completed", {
      sessionId: job.sessionId,
      jobId: job.id,
      command: job.command,
      success: job.success,
      exitCode: job.exitCode,
    });
  }
  return result(job, {});
}

export default function processPlugin() {
  return {
    name: "process",
    capabilities: [
      {
        name: "process.exec",
        signature: "process.exec({ command, backgroundAfterMs? })",
        description: "Run a shell command. It backgrounds after 3000ms by default; pass 0 to background immediately.",
        returns: "A completed result, or { status: \u0022running\u0022, jobId, stdout, stderr, cursor }.",
        errors: "Fails when arguments are invalid, the shell cannot start, or a foreground call is cancelled.",
        async run({ command, backgroundAfterMs = 3000 }, context) {
          if (typeof command !== "string" || command.length === 0) {
            throw new Error("command must be a non-empty string");
          }
          if (!Number.isSafeInteger(backgroundAfterMs) || backgroundAfterMs < 0) {
            throw new Error("backgroundAfterMs must be a non-negative integer");
          }
          return await spawn(command, backgroundAfterMs, context);
        },
      },
      {
        name: "process.poll",
        signature: "process.poll({ jobId, cursor?, waitMs? })",
        description: "Wait up to 5000ms by default for a background command, then read output produced after an optional cursor. Pass waitMs: 0 to check immediately.",
        returns: "{ jobId, status, stdout, stderr, cursor, success?, exitCode? }.",
        errors: "Fails when the job is unknown, the cursor is invalid, or waitMs is not a non-negative integer.",
        async run({ jobId, cursor, waitMs = 5000 }) {
          const job = requireJob(jobId);
          if (!Number.isSafeInteger(waitMs) || waitMs < 0) {
            throw new Error("waitMs must be a non-negative integer");
          }
          if (job.status === "running" && waitMs > 0) {
            await Promise.race([
              job.completion,
              new Promise((resolve) => setTimeout(resolve, waitMs)),
            ]);
          }
          return result(job, cursor);
        },
      },
      {
        name: "process.kill",
        signature: "process.kill({ jobId })",
        description: "Terminate a running background command.",
        returns: "The command's completed result after termination.",
        errors: "Fails when the job is unknown or cannot be terminated.",
        async run({ jobId }) {
          const job = requireJob(jobId);
          if (job.status === "running") job.child.kill("SIGTERM");
          await job.completion;
          return result(job, {});
        },
      },
    ],
  };
}
