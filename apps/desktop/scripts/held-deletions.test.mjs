import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { test } from "node:test";
import ts from "typescript";

// The banner's answerer is plain TypeScript with its steps injected, so it runs here without React or
// Tauri: transpiled the way Vite strips types, then imported.
const source = readFileSync(
  join(dirname(fileURLToPath(import.meta.url)), "..", "src", "heldDeletions.ts"),
  "utf8",
);
const { outputText } = ts.transpileModule(source, {
  compilerOptions: { module: ts.ModuleKind.ESNext, target: ts.ScriptTarget.ES2020 },
});
const { confirmStillHeld, createHeldDeletionsAnswerer, RELEASE_POLLS, restoreStillHeld } = await import(
  `data:text/javascript;base64,${Buffer.from(outputText).toString("base64")}`
);

/** A banner whose pause clears `clearsAfter` reads after the answer, recording what was called. */
function banner({ held = true, clearsAfter = 1, askAnswer = true, askGate } = {}) {
  const calls = { asks: 0, answers: 0, reads: 0 };
  let answeredAt = null;
  const steps = {
    stillHeld: async () => {
      calls.reads++;
      if (!held) return false;
      return answeredAt === null || calls.reads - answeredAt < clearsAfter;
    },
    ask: async () => {
      calls.asks++;
      if (askGate) await askGate;
      return askAnswer;
    },
    answer: async () => {
      calls.answers++;
      answeredAt = calls.reads;
    },
    // Yields to the event loop, so a loop that never ends is caught by the test's timeout.
    sleep: () => new Promise((resolve) => setImmediate(resolve)),
  };
  return { steps, calls };
}

// DBSYNC-127: one click on "Confirm & resume" showed the confirmation twice.
// Proof this test can fail: without the busy flag, the second call asks while the first dialog is open.
test("a second click while the question is open asks nothing", async () => {
  const answer = createHeldDeletionsAnswerer();
  let open;
  const gate = new Promise((resolve) => (open = resolve));
  const { steps, calls } = banner({ askGate: gate });

  const first = answer(steps);
  await new Promise((resolve) => setImmediate(resolve));
  const second = answer(steps);
  open();

  assert.equal(await second, "busy");
  assert.equal(await first, "answered");
  assert.equal(calls.asks, 1);
  assert.equal(calls.answers, 1);
});

// The banner left on screen after the answer, measured live: the second click came 18 s later.
// Proof this test can fail: asking without reading the pause afresh opens the dialog for nothing.
test("a click on a banner whose question is gone asks nothing", async () => {
  const answer = createHeldDeletionsAnswerer();
  const { steps, calls } = banner({ held: false });

  assert.equal(await answer(steps), "gone");
  assert.equal(calls.asks, 0);
  assert.equal(calls.answers, 0);
});

// Proof this test can fail: returning right after the answer re-enables the button while the banner
// still shows the question, which is how the second click happened.
test("after the answer the button stays busy until the pause clears", async () => {
  const answer = createHeldDeletionsAnswerer();
  const { steps, calls } = banner({ clearsAfter: 4 });

  assert.equal(await answer(steps), "answered");
  assert.ok(calls.reads >= 5, `read until clear: ${calls.reads}`);
  const again = banner({ held: false });
  assert.equal(await answer(again.steps), "gone", "free again afterwards");
});

test("a pause that never clears does not keep the button busy for good", { timeout: 2000 }, async () => {
  const answer = createHeldDeletionsAnswerer();
  const { steps, calls } = banner({ clearsAfter: Number.POSITIVE_INFINITY });

  assert.equal(await answer(steps), "answered");
  assert.equal(calls.reads, 1 + RELEASE_POLLS);
});

test("a cancelled question sends no answer and frees the button", async () => {
  const answer = createHeldDeletionsAnswerer();
  const { steps, calls } = banner({ askAnswer: false });

  assert.equal(await answer(steps), "declined");
  assert.equal(calls.answers, 0);
  assert.equal(await answer(banner().steps), "answered");
});

// Found in review: a dashboard read that failed made the click do nothing, where it used to ask. The host
// checks that the question is on screen before it records the answer, so an unknown state still asks.
// After the answer, an unknown read ends the wait rather than keeping the button busy.
// Proof this test can fail: treating an unknown read as "gone"; waiting on through unknown reads.
test("a click asks when the pause cannot be read", async () => {
  const answer = createHeldDeletionsAnswerer();
  let asked = 0;
  let answered = 0;
  let reads = 0;
  const steps = {
    stillHeld: async () => (reads++, null),
    ask: async () => (asked++, true),
    answer: async () => void answered++,
    sleep: () => new Promise((resolve) => setImmediate(resolve)),
  };

  assert.equal(await answer(steps), "answered");
  assert.equal(asked, 1);
  assert.equal(answered, 1);
  assert.equal(reads, 2, "one read before asking, one after the answer");
});

// DBSYNC-127 re-review: a recorded confirmation hid every button, so "Restore files" could no longer
// replace it before the host took it. Only "Confirm & resume" closes on a recorded answer.
// Proof this test can fail: restore closing on `massDeleteAnswered`; confirm ignoring it.
test("a recorded answer closes confirm but leaves restore open", () => {
  const held = { massDeletePaused: true, massDeleteRestorable: true, massDeleteAnswered: false };
  const answered = { ...held, massDeleteAnswered: true };
  const released = { ...answered, massDeletePaused: false };

  assert.equal(confirmStillHeld(held), true);
  assert.equal(confirmStillHeld(answered), false);
  assert.equal(restoreStillHeld(answered), true);
  assert.equal(restoreStillHeld({ ...answered, massDeleteRestorable: false }), false);
  assert.equal(confirmStillHeld(released), false);
  assert.equal(restoreStillHeld(released), false);
});
