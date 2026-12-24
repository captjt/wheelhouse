// How long a read waits for its hub, and when it asks again. A connection
// can go quiet without failing: the phone slept, the network changed, a Mac
// closed its lid. The browser then waits on it for minutes, and a page that
// waits with it stays blank. So a read that hears nothing for a while is
// given up on and asked again. Pure, so `npm test` covers it
// (test/patience.test.mts); live.tsx reads through it.

/** How long a hub may say nothing before a read of it is given up on. */
export const QUIET = 15_000;

/** The same for what a hub answers at once, a docket's page and its own state: a page waits on these to show anything. */
export const QUIET_PAGE = 5000;

/** The longest it's ever waited on, however often it's been tried. */
const QUIET_MAX = 60_000;

/** What a stalled read says of itself. */
export const STALLED = "Wheelhouse isn't answering. Trying again…";

/** The hub said nothing for too long. Asked again, never taken as an answer. */
export class Stalled extends Error {
  constructor() {
    super(STALLED);
    this.name = "Stalled";
  }
}

/** How long to wait on the read after `stalls` that stalled in a row: longer each time, so an answer that's only slow still comes. */
export const quietFor = (stalls: number, quiet = QUIET): number => Math.min(QUIET_MAX, quiet * 2 ** Math.max(0, stalls));

/** How long after the `n`th failure in a row to ask again. */
export const retryAfter = (n: number): number => [1000, 2000, 5000, 10_000][Math.max(0, n - 1)] ?? 30_000;

/** Whether a failed read is worth asking again by itself: it never got an answer. One the hub refused is an answer. */
export const unanswered = (e: unknown): boolean => e instanceof Stalled || e instanceof TypeError;

/**
 * A GET's answer and its whole body, given up on (`Stalled`) once nothing
 * has arrived for `quiet` ms: not the first byte, nor the next. A long
 * answer over a slow network keeps going for as long as it keeps coming.
 * `signal` gives up on it at once; `onHeard` is called as each part arrives.
 */
export async function patientText(
  url: string,
  init: RequestInit,
  quiet: number,
  signal?: AbortSignal,
  onHeard?: () => void,
  ask: typeof fetch = fetch,
): Promise<{ res: Response; text: string }> {
  const stop = new AbortController();
  let stalled = false;
  let timer: ReturnType<typeof setTimeout> | undefined;
  const heard = () => {
    clearTimeout(timer);
    timer = setTimeout(() => {
      stalled = true;
      stop.abort();
    }, quiet);
  };
  const off = () => stop.abort();
  if (signal?.aborted) stop.abort();
  signal?.addEventListener("abort", off);
  heard();
  try {
    const res = await ask(url, { ...init, signal: stop.signal });
    heard();
    onHeard?.();
    if (!res.body) return { res, text: await res.text() };
    const reader = res.body.getReader();
    const words = new TextDecoder();
    let text = "";
    for (;;) {
      const { done, value } = await reader.read();
      if (done) return { res, text: text + words.decode() };
      heard();
      onHeard?.();
      text += words.decode(value, { stream: true });
    }
  } catch (e) {
    throw stalled ? new Stalled() : e;
  } finally {
    clearTimeout(timer);
    signal?.removeEventListener("abort", off);
  }
}
