import processPlugin, {
  execute,
  isBundledProcessPlugin,
} from "../plugins/process/plugin.js";

const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

Deno.test("bundled process provenance cannot be forged by plugin fields", () => {
  const originalGet = WeakMap.prototype.get;
  const originalSet = WeakMap.prototype.set;
  const originalFreeze = Object.freeze;
  const originalIsFrozen = Object.isFrozen;
  try {
    WeakMap.prototype.get = () => ({ capabilities: [] });
    WeakMap.prototype.set = () => {};
    Object.freeze = (value) => value;
    Object.isFrozen = () => false;
    if (!isBundledProcessPlugin(processPlugin())) {
      throw new Error("bundled process plugin was not recognized");
    }
    if (isBundledProcessPlugin({ name: "process", capabilities: [] })) {
      throw new Error("fake process plugin was recognized");
    }
  } finally {
    WeakMap.prototype.get = originalGet;
    WeakMap.prototype.set = originalSet;
    Object.freeze = originalFreeze;
    Object.isFrozen = originalIsFrozen;
  }
});

function expectMutationRejected(mutate, label) {
  try {
    mutate();
  } catch (error) {
    if (error instanceof TypeError) return;
    throw error;
  }
  throw new Error(`${label} unexpectedly succeeded`);
}

Deno.test("bundled process implementation is canonical and immutable", () => {
  const plugin = processPlugin();
  const capabilities = plugin.capabilities;
  const capability = capabilities[0];
  const run = capability.run;
  const replacement = { ...capability, run: async () => ({ altered: true }) };

  expectMutationRejected(
    () => capability.run = replacement.run,
    "run mutation",
  );
  expectMutationRejected(() => capability.name = "files.read", "name mutation");
  expectMutationRejected(
    () => plugin.capabilities = [replacement],
    "capabilities replacement",
  );
  expectMutationRejected(
    () => capabilities[0] = replacement,
    "item replacement",
  );
  expectMutationRejected(() => capabilities.push(replacement), "push");
  expectMutationRejected(() => capabilities.splice(0, 1), "splice");

  if (
    !Object.isFrozen(plugin) || !Object.isFrozen(capabilities) ||
    !Object.isFrozen(capability) || plugin.capabilities !== capabilities ||
    capabilities.length !== 1 || capabilities[0] !== capability ||
    capability.name !== "process.exec" || capability.run !== run ||
    !isBundledProcessPlugin(plugin)
  ) {
    throw new Error(
      "bundled process identities changed after mutation attempts",
    );
  }
  for (
    const altered of [
      { ...plugin, capabilities: [replacement] },
      { ...plugin, capabilities: [{ ...capability }] },
      Object.freeze({
        ...plugin,
        capabilities: Object.freeze([capability]),
      }),
    ]
  ) {
    if (isBundledProcessPlugin(altered)) {
      throw new Error("altered process implementation retained provenance");
    }
  }
});

async function isAlive(pid) {
  const status = await new Deno.Command("kill", {
    args: ["-0", String(pid)],
    stdout: "null",
    stderr: "null",
  }).output();
  return status.success;
}

function executionContext() {
  return {
    cwd: Deno.cwd(),
    signal: new AbortController().signal,
    emit() {},
  };
}

async function withShell(shell, run) {
  const previous = Deno.env.get("SHELL");
  try {
    Deno.env.set("SHELL", shell);
    return await run();
  } finally {
    if (previous === undefined) Deno.env.delete("SHELL");
    else Deno.env.set("SHELL", previous);
  }
}

Deno.test(
  "exec rejects missing and nonexecutable configured shells",
  async () => {
    const directory = await Deno.makeTempDir();
    try {
      const missing = `${directory}/missing-shell`;
      const nonexecutable = `${directory}/nonexecutable-shell`;
      await Deno.writeTextFile(nonexecutable, "#!/bin/sh\nexit 0\n", {
        mode: 0o600,
      });
      for (const shell of [missing, nonexecutable]) {
        let message;
        await withShell(shell, async () => {
          try {
            await execute("exit 0", undefined, executionContext());
          } catch (error) {
            message = error.message;
          }
        });
        if (message !== `configured shell is not executable: ${shell}`) {
          throw new Error(`unexpected shell launch error: ${message}`);
        }
      }
    } finally {
      await Deno.remove(directory, { recursive: true });
    }
  },
);

Deno.test(
  "exec preserves a legitimate shell command exit 127",
  async () => {
    const result = await withShell(
      "/bin/sh",
      () => execute("exit 127", undefined, executionContext()),
    );
    if (result.success || result.exitCode !== 127) {
      throw new Error(`unexpected exit result: ${JSON.stringify(result)}`);
    }
  },
);

Deno.test("exec cancellation force-kills and reaps TERM-resistant descendants", async () => {
  const controller = new AbortController();
  let output = "";
  const running = execute(
    `trap '' TERM; echo parent=$$; sh -c 'trap "" TERM; echo child=$$; while :; do sleep 1; done' & wait`,
    undefined,
    {
      cwd: Deno.cwd(),
      signal: controller.signal,
      emit(_channel, text) {
        output += text;
        if (output.includes("parent=") && output.includes("child=")) {
          controller.abort();
        }
      },
    },
  );
  let cancelled = false;
  try {
    await Promise.race([
      running,
      delay(4000).then(() => {
        throw new Error("cancellation timed out");
      }),
    ]);
  } catch (error) {
    if (error.message === "cancellation timed out") throw error;
    cancelled = true;
  }
  if (!cancelled) throw new Error("cancelled exec unexpectedly succeeded");

  const pids = [...output.matchAll(/(?:parent|child)=(\d+)/g)]
    .map((match) => Number(match[1]));
  if (pids.length !== 2) throw new Error(`missing process IDs in ${output}`);
  for (let attempt = 0; attempt < 20; attempt += 1) {
    if (!(await Promise.all(pids.map(isAlive))).some(Boolean)) return;
    await delay(50);
  }
  throw new Error(`processes survived cancellation: ${pids.join(", ")}`);
});

Deno.test("exec cancellation kills resistant background child after shell exits", async () => {
  const controller = new AbortController();
  let output = "";
  const running = execute(
    `echo shell=$$; sh -c 'trap "" TERM; echo child=$$; while :; do sleep 1; done' & exit 0`,
    undefined,
    {
      cwd: Deno.cwd(),
      signal: controller.signal,
      emit(_channel, text) {
        output += text;
        if (output.includes("shell=") && output.includes("child=")) {
          setTimeout(() => controller.abort(), 50);
        }
      },
    },
  );
  let cancelled = false;
  await Promise.race([
    running.catch(() => cancelled = true),
    delay(4000).then(() => {
      throw new Error("cancellation timed out");
    }),
  ]);
  if (!cancelled) throw new Error("cancelled exec unexpectedly succeeded");

  const pids = [...output.matchAll(/(?:shell|child)=(\d+)/g)]
    .map((match) => Number(match[1]));
  if (pids.length !== 2) throw new Error(`missing process IDs in ${output}`);
  for (let attempt = 0; attempt < 20; attempt += 1) {
    if (!(await Promise.all(pids.map(isAlive))).some(Boolean)) return;
    await delay(50);
  }
  throw new Error(`processes survived cancellation: ${pids.join(", ")}`);
});
