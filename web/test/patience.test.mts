// How long a read waits, and when it asks again (src/patience.ts).
import assert from "node:assert/strict";
import { createServer, type RequestListener } from "node:http";
import type { AddressInfo } from "node:net";
import { test } from "node:test";
import { patientText, QUIET, quietFor, retryAfter, Stalled, unanswered } from "../src/patience.ts";

/** A hub that answers as `f` says, for the length of one test. */
async function withHub(f: RequestListener, run: (url: string) => Promise<void>) {
  const hub = createServer(f).listen(0, "127.0.0.1");
  await new Promise((r) => hub.once("listening", r));
  try {
    await run(`http://127.0.0.1:${(hub.address() as AddressInfo).port}/api/x`);
  } finally {
    hub.closeAllConnections();
    hub.close();
  }
}

test("a hub that never answers is given up on, and it's worth asking again", async () => {
  await withHub(() => {}, async (url) => {
    const e = await patientText(url, {}, 60).then(() => null, (x: unknown) => x);
    assert.ok(e instanceof Stalled);
    assert.ok(unanswered(e));
  });
});

test("one that goes quiet part way is given up on too", async () => {
  await withHub((_q, r) => void r.write('{"half":'), async (url) => {
    await assert.rejects(patientText(url, {}, 60), Stalled);
  });
});

test("a long answer that keeps coming is never cut off, and its words survive the cuts", async () => {
  // Longer in all than the quiet allowed, with a character split across two parts.
  const said = Buffer.from("décidé ✓ ".repeat(4));
  await withHub(
    (_q, r) => {
      let at = 0;
      const next = () => (at < said.length ? (r.write(said.subarray(at, (at += 7))), setTimeout(next, 40)) : r.end());
      next();
    },
    async (url) => {
      let heard = 0;
      const t = Date.now();
      const { res, text } = await patientText(url, {}, 150, undefined, () => heard++);
      assert.equal(res.status, 200);
      assert.equal(text, said.toString());
      assert.ok(Date.now() - t > 150, "it took longer than the quiet allowed");
      assert.ok(heard > 2);
    },
  );
});

test("a refusal is an answer: read, and not asked again by itself", async () => {
  await withHub((_q, r) => void r.writeHead(404).end('{"error":"no docket D-9"}'), async (url) => {
    const { res, text } = await patientText(url, {}, 500);
    assert.equal(res.status, 404);
    assert.equal(text, '{"error":"no docket D-9"}');
  });
  assert.equal(unanswered(new Error("no docket D-9")), false);
});

test("dropped by its reader, it isn't a stall", async () => {
  await withHub(() => {}, async (url) => {
    const stop = new AbortController();
    setTimeout(() => stop.abort(), 20);
    const e = await patientText(url, {}, 5000, stop.signal).then(() => null, (x: unknown) => x);
    assert.ok(e && !(e instanceof Stalled));
    await assert.rejects(patientText(url, {}, 5000, stop.signal), "one already dropped never waits");
  });
});

test("a hub that isn't there is asked again", async () => {
  let url = "";
  await withHub(() => {}, async (u) => void (url = u));
  const e = await patientText(url, {}, 5000).then(() => null, (x: unknown) => x);
  assert.ok(unanswered(e));
});

test("each stall waits longer, each failure asks later, both up to a limit", () => {
  assert.deepEqual([0, 1, 2, 9].map((n) => quietFor(n)), [QUIET, 2 * QUIET, 60_000, 60_000]);
  assert.equal(quietFor(0, 10_000), 10_000);
  assert.deepEqual([1, 2, 3, 4, 5, 50].map(retryAfter), [1000, 2000, 5000, 10_000, 30_000, 30_000]);
});
