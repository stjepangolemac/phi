import processPlugin, {
  execute,
  isBundledProcessPlugin,
} from "../plugins/process/plugin.js";

const delay = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

Deno.test("bundled process provenance cannot be forged by plugin fields", () => {
  const originalAdd = WeakSet.prototype.add;
  const originalHas = WeakSet.prototype.has;
  try {
    WeakSet.prototype.add = () => {};
    WeakSet.prototype.has = () => true;
    if (!isBundledProcessPlugin(processPlugin())) {
      throw new Error("bundled process plugin was not recognized");
    }
    if (isBundledProcessPlugin({ name: "process", capabilities: [] })) {
      throw new Error("fake process plugin was recognized");
    }
  } finally {
    WeakSet.prototype.add = originalAdd;
    WeakSet.prototype.has = originalHas;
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
