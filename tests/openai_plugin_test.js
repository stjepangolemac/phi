import { readSse, retryPrematureResponse } from "../plugins/openai/plugin.js";

function stream(...events) {
  const body = events
    .map((event) => `data: ${JSON.stringify(event)}\n\n`)
    .join("");
  return new Response(body, { status: 200 });
}

async function expectError(promise, expected) {
  try {
    await promise;
  } catch (error) {
    if (!error.message.includes(expected)) {
      throw new Error(
        `expected ${JSON.stringify(expected)}, got ${
          JSON.stringify(error.message)
        }`,
      );
    }
    return;
  }
  throw new Error(`expected ${JSON.stringify(expected)} error`);
}

Deno.test("readSse accepts a completed response", async () => {
  const events = [];
  await readSse(
    stream(
      { type: "response.output_text.delta", delta: "done" },
      { type: "response.completed", response: { usage: { output_tokens: 1 } } },
    ),
    (event) => events.push(event),
  );
  if (events.length !== 2) {
    throw new Error(`expected 2 events, got ${events.length}`);
  }
});

Deno.test("readSse accepts an unterminated final frame", async () => {
  const response = new Response(
    `data: ${JSON.stringify({ type: "response.completed", response: {} })}`,
    { status: 200 },
  );
  await readSse(response, () => {});
});

Deno.test("readSse rejects a premature close", async () => {
  await expectError(
    readSse(stream({ type: "response.created", response: {} }), () => {}),
    "ended before response.completed",
  );
});

Deno.test("readSse reports failed and incomplete responses", async () => {
  await expectError(
    readSse(
      stream({
        type: "response.failed",
        response: { error: { message: "provider failed" } },
      }),
      () => {},
    ),
    "provider failed",
  );
  await expectError(
    readSse(
      stream({
        type: "response.incomplete",
        response: { incomplete_details: { reason: "max_output_tokens" } },
      }),
      () => {},
    ),
    "max_output_tokens",
  );
});

Deno.test("readSse reports streaming errors", async () => {
  await expectError(
    readSse(stream({ type: "error", message: "stream failed" }), () => {}),
    "stream failed",
  );
});

Deno.test("retryPrematureResponse retries one safe interruption", async () => {
  let attempts = 0;
  const result = await retryPrematureResponse(() => {
    attempts += 1;
    if (attempts === 1) {
      const error = new Error("interrupted");
      error.retryable = true;
      throw error;
    }
    return "done";
  }, new AbortController().signal);
  if (result !== "done") throw new Error(`unexpected result: ${result}`);
  if (attempts !== 2) throw new Error(`expected 2 attempts, got ${attempts}`);
});
