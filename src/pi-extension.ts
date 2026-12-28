// Wheelhouse for Pi: tells the Wheelhouse hub when this Pi session starts,
// what you asked it, and what it answered, the way Claude Code's hooks do,
// so the docket's record has the prompts, the replies and the session, and
// injects any automatic repo memory the hub returns right before each turn.
//
// Written by `wh hooks install`, and rewritten (your edits lost) on the next
// one; `wh hooks remove` deletes it. Reporting never blocks typing or session
// start: each report runs `wh hook --agent pi EVENT` in order and gives up
// after a few seconds; `before_agent_start` waits up to that cap for any
// pending memory hand-out and returns a hidden custom message when found.
// Outside a Rex pane (or Wheelhouse run), and in print, JSON and RPC runs
// (another agent running `pi -p`), it does nothing.
//
// wheelhouse-pi-extension v2

import { spawn } from "node:child_process";

const WH: string = "__WH__";
/** How long a fast hook (`SessionStart` / `Stop`) may take before it's dropped. */
const TIMEOUT_MS = 3000;
/** How long a prompt hook (`UserPromptSubmit`) may take: hub picks within 3.5 s, client waits 4 s. */
const PROMPT_TIMEOUT_MS = 4500;
/** Cap captured stdout from `wh hook` so malformed output can't grow unbounded. */
const MAX_STDOUT = 64 * 1024;
/** Reports waiting behind a slow hub; past this, new ones are dropped. */
const MAX_QUEUED = 32;

const active = Boolean((process.env.REX_BLOCK ?? "").trim() || (process.env.WH_RUN_TOKEN_FILE ?? "").trim());

let queue: Promise<void> = Promise.resolve();
let queued = 0;

function parseContext(out: string): string | undefined {
  const s = out.trim();
  if (!s) return undefined;
  try {
    const parsed = JSON.parse(s);
    if (typeof parsed?.context === "string" && parsed.context.trim()) {
      return parsed.context;
    }
  } catch {
    // Ignore non-JSON output; memory is best-effort.
  }
  return undefined;
}

function run(event: string, payload: Record<string, unknown>): Promise<string | undefined> {
  return new Promise((resolve) => {
    let settled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let stdout = "";
    const finish = (ctx?: string) => {
      if (settled) return;
      settled = true;
      if (timer) clearTimeout(timer);
      resolve(ctx);
    };
    try {
      const child = spawn(WH, ["hook", "--agent", "pi", event], { stdio: ["pipe", "pipe", "ignore"] });
      const timeout = event === "UserPromptSubmit" ? PROMPT_TIMEOUT_MS : TIMEOUT_MS;
      timer = setTimeout(() => {
        child.kill();
        finish(undefined);
      }, timeout);
      timer.unref?.();
      child.stdout?.setEncoding("utf8");
      child.stdout?.on("data", (chunk: string) => {
        if (stdout.length < MAX_STDOUT) {
          stdout += chunk.slice(0, MAX_STDOUT - stdout.length);
        }
      });
      child.stdout?.on("error", () => {});
      child.on("error", () => finish(undefined));
      child.on("close", () => finish(parseContext(stdout)));
      child.stdin?.on("error", () => {});
      child.stdin?.end(JSON.stringify(payload));
    } catch {
      finish(undefined);
    }
  });
}

function report(event: string, payload: Record<string, unknown>): Promise<string | undefined> {
  if (!active || queued >= MAX_QUEUED) return Promise.resolve(undefined);
  queued++;
  const p = queue.then(() => run(event, payload));
  queue = p.then(
    () => {},
    () => {},
  );
  p.finally(() => {
    queued--;
  });
  return p;
}

function waitCapped<T>(promise: Promise<T>, ms: number, fallback: T): Promise<T> {
  return new Promise((resolve) => {
    let settled = false;
    const timer = setTimeout(() => {
      if (settled) return;
      settled = true;
      resolve(fallback);
    }, ms);
    timer.unref?.();
    promise.then(
      (v) => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve(v);
      },
      () => {
        if (settled) return;
        settled = true;
        clearTimeout(timer);
        resolve(fallback);
      },
    );
  });
}

/** The words of an assistant message, without its thinking or tool calls. */
function words(message: any): string {
  const content = message?.content;
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content
    .filter((b: any) => b?.type === "text" && typeof b.text === "string")
    .map((b: any) => b.text)
    .join("\n\n")
    .trim();
}

/** Pi's reason a session started, as Wheelhouse's record names it. */
const SOURCES: Record<string, string> = { startup: "startup", reload: "startup", new: "clear", resume: "resume", fork: "fork" };

export default function wheelhouse(pi: any): void {
  if (!active) return;
  // The last assistant message of the run under way: its words and how it ended.
  let last: { text: string; stop: string } | undefined;
  // Pending memory context returned by the hub for this session or the prompt just entered.
  let sessionCtx: Promise<string | undefined> | undefined;
  let promptCtx: { prompt: string; promise: Promise<string | undefined> } | undefined;

  const session = (ctx: any) => {
    const sm = ctx?.sessionManager;
    const id = sm?.getSessionId?.();
    return {
      session_id: typeof id === "string" ? id : undefined,
      cwd: typeof ctx?.cwd === "string" ? ctx.cwd : undefined,
      transcript_path: sm?.getSessionFile?.() ?? undefined,
    };
  };
  const interactive = (ctx: any) => ctx?.mode === "tui";

  // `pi -c`, `pi -r` and `pi --session` start Pi with a session that has
  // a conversation already: Pi says "startup", but it's one resumed.
  const resumed = (ctx: any) => {
    try {
      const entries = ctx?.sessionManager?.getEntries?.();
      return Array.isArray(entries) && entries.some((e: any) => e?.type === "message");
    } catch {
      return false;
    }
  };

  pi.on("session_start", (event: any, ctx: any) => {
    if (!interactive(ctx)) return;
    last = undefined;
    promptCtx = undefined;
    const source = event?.reason === "startup" && resumed(ctx) ? "resume" : (SOURCES[event?.reason] ?? "startup");
    sessionCtx = report("SessionStart", { ...session(ctx), source });
  });

  pi.on("input", (event: any, ctx: any) => {
    // Text another extension sent isn't yours.
    if (!interactive(ctx) || event?.source === "extension") return;
    const prompt = typeof event?.text === "string" ? event.text.trim() : "";
    if (prompt) {
      promptCtx = { prompt, promise: report("UserPromptSubmit", { ...session(ctx), prompt }) };
    }
  });

  pi.on("before_agent_start", async (event: any, ctx: any) => {
    if (!interactive(ctx)) return undefined;
    const sp = sessionCtx;
    sessionCtx = undefined;
    const pp = promptCtx;
    const turnPrompt = typeof event?.prompt === "string" ? event.prompt.trim() : undefined;
    const matchedPrompt = pp && (turnPrompt === undefined || turnPrompt === pp.prompt) ? pp.promise : undefined;
    if (matchedPrompt) promptCtx = undefined;
    if (!sp && !matchedPrompt) return undefined;

    const [sText, pText] = await waitCapped(
      Promise.all([sp ?? Promise.resolve(undefined), matchedPrompt ?? Promise.resolve(undefined)]),
      PROMPT_TIMEOUT_MS,
      [undefined, undefined] as [string | undefined, string | undefined],
    );
    const parts = [sText, pText].filter((s): s is string => typeof s === "string" && s.trim().length > 0);
    if (parts.length === 0) return undefined;
    return {
      message: {
        customType: "wheelhouse-memory",
        content: parts.join("\n\n"),
        display: false,
      },
    };
  });

  pi.on("agent_start", () => {
    last = undefined;
  });

  pi.on("message_end", (event: any) => {
    const m = event?.message;
    if (m?.role === "assistant") last = { text: words(m), stop: String(m.stopReason ?? "") };
  });

  pi.on("agent_settled", (event: any, ctx: any) => {
    const done = last;
    last = undefined;
    // A turn you stopped, or one that failed, has no answer to keep.
    if (!interactive(ctx) || event?.aborted || !done || done.stop === "error" || done.stop === "aborted" || !done.text) return;
    report("Stop", { ...session(ctx), last_assistant_message: done.text });
  });
}
