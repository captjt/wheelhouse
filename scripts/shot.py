#!/usr/bin/env python3
"""Deterministic Playwright WebKit screenshot and pixel-diff tool for Wheelhouse.

Runs via `uv run --with playwright --with pillow python -I scripts/shot.py ...`
(no new npm dependency). WebKit only:
  - desktop: 1440x900 @2x
  - phone:   390x844 @3x
  - hero:    1280x800 @1x
  - social:  1280x640 @1x

Modes:
  Single shot (drop-in for screenshots.sh and team-screenshots.sh):
    shot.py URL OUT.png light|dark desktop|phone|hero|social [SCRIPT] [--now MS]

  Batch manifest (one browser session for many shots):
    shot.py --batch MANIFEST.json [--now MS]

  Made-up world (every view screenshots.sh takes, plus Settings, Light & Dark):
    shot.py --world BASE_URL OUT_DIR [--now MS] [--only images] [--pick GLOB,...]
    (--pick takes only the shots whose names match, e.g. "traffic-*,phone-*")

Shots render SHOT_JOBS at a time (default 6), and each waits until its page
settles (no fetch in flight, nothing changed for SHOT_QUIET ms, default 400)
rather than the whole of its wait, which becomes the cap. SHOT_FIXED=1 waits
the whole of every wait, as before.

  The world's shots' names, without a world (scripts/shots.sh picks by them):
    shot.py --names

  Pixel diff (exits non-zero on any changed, missing, or extra image):
    shot.py --diff DIR_A DIR_B
"""

from __future__ import annotations

import datetime as dt
import json
import os
import re
import shutil
import subprocess
import sys
import urllib.request
from pathlib import Path

SIZES = {
    "desktop": (1440, 900, 2, False),
    "phone": (390, 844, 3, True),
    "hero": (1280, 800, 1, False),
    "social": (1280, 640, 1, False),
}

DETERMINISTIC_CSS = """
*, *::before, *::after {
  animation: none !important;
  animation-duration: 0s !important;
  animation-delay: 0s !important;
  transition: none !important;
  transition-duration: 0s !important;
  transition-delay: 0s !important;
  scroll-behavior: auto !important;
  caret-color: transparent !important;
}
::-webkit-scrollbar {
  display: none !important;
  width: 0 !important;
  height: 0 !important;
}
* {
  scrollbar-width: none !important;
}
"""


def freeze_clock_js(now_ms: int) -> str:
    return f"""
(() => {{
  const FIXED = {now_ms};
  const RealDate = Date;
  class FrozenDate extends RealDate {{
    constructor(...args) {{
      if (args.length === 0) super(FIXED);
      else super(...args);
    }}
    static now() {{ return FIXED; }}
  }}
  const DateProxy = new Proxy(FrozenDate, {{
    apply() {{ return new RealDate(FIXED).toString(); }},
  }});
  Object.defineProperty(window, "Date", {{
    value: DateProxy,
    writable: true,
    configurable: true,
  }});
  // Clamp live background poll timestamps (e.g. review.last_scan_at) to the
  // frozen clock so "Checked GitHub 1m ago" never drifts between runs.
  const clampedIso = new RealDate(FIXED - 60000).toISOString().replace(/\\.\\d{{3}}Z$/, "Z");
  const origFetch = window.fetch.bind(window);
  window.fetch = async (input, init) => {{
    const res = await origFetch(input, init);
    const url = typeof input === "string" ? input : input instanceof Request ? input.url : String(input);
    if (res.ok && /\\/api\\/state(\\?|$)/.test(url)) {{
      try {{
        const data = await res.clone().json();
        if (data && typeof data === "object") {{
          for (const k of ["review", "build"]) {{
            const sec = data[k];
            if (sec && typeof sec === "object") {{
              if (sec.last_scan_at) sec.last_scan_at = clampedIso;
              if (sec.last_scan) sec.last_scan = clampedIso;
              if (sec.doing) sec.doing = null;
            }}
          }}
          const headers = new Headers(res.headers);
          headers.delete("content-length");
          headers.delete("content-encoding");
          return new Response(JSON.stringify(data), {{
            status: res.status,
            statusText: res.statusText,
            headers,
          }});
        }}
      }} catch {{}}
    }}
    return res;
  }};
}})();
"""


def inject_css_js() -> str:
    css = json.dumps(DETERMINISTIC_CSS)
    return f"""
(() => {{
  const inject = () => {{
    if (document.querySelector("style[data-shot-deterministic]")) return;
    const s = document.createElement("style");
    s.setAttribute("data-shot-deterministic", "1");
    s.textContent = {css};
    (document.head || document.documentElement).appendChild(s);
  }};
  if (document.readyState === "loading") {{
    document.addEventListener("DOMContentLoaded", inject, {{ once: true }});
  }} else {{
    inject();
  }}
}})();
"""


def parse_size(spec: str) -> tuple[int, int, int, bool]:
    if spec in SIZES:
        return SIZES[spec]
    # WxH or WxH@S
    scale = 1
    dims = spec
    if "@" in spec:
        dims, s = spec.split("@", 1)
        scale = int(s)
    w_s, h_s = dims.lower().split("x", 1)
    return int(w_s), int(h_s), scale, False


def api_get(base: str, path: str):
    req = urllib.request.Request(f"{base.rstrip('/')}{path}", headers={"x-wheelhouse": "1"})
    with urllib.request.urlopen(req, timeout=15) as r:
        return json.loads(r.read().decode("utf-8"))


def parse_iso_ms(text: str | None) -> int | None:
    if not text or not isinstance(text, str):
        return None
    try:
        s = text[:-1] + "+00:00" if text.endswith("Z") else text
        return int(dt.datetime.fromisoformat(s).timestamp() * 1000)
    except ValueError:
        return None


def anchor_now_ms(base: str) -> int:
    """Derive a deterministic clock from the hub's state so back-to-back runs
    against the same made-up world always render identical relative ages."""
    state = api_get(base, "/api/state")
    latest = 0
    for d in state.get("dockets", []):
        for ts in (d.get("updated_at"), d.get("created_at"), (d.get("live") or {}).get("since")):
            ms = parse_iso_ms(ts)
            if ms and ms > latest:
                latest = ms
    if latest <= 0:
        latest = int(dt.datetime(2026, 6, 1, 12, 0, 0, tzinfo=dt.timezone.utc).timestamp() * 1000)
    # Anchor 2 minutes past the newest fixture timestamp, rounded to a whole minute.
    return ((latest + 120_000) // 60_000) * 60_000


_REAL_TAILNET_NEEDLES: list[str] | None = None


def real_tailnet_needles() -> list[str]:
    """Read the host's real tailscale DNSName and LoginName once (in memory only)
    so screenshot captures fail if a made-up world ever leaks real tailnet info."""
    global _REAL_TAILNET_NEEDLES
    if _REAL_TAILNET_NEEDLES is not None:
        return _REAL_TAILNET_NEEDLES
    needles: list[str] = []
    ts = shutil.which("tailscale")
    if not ts:
        mac_ts = "/Applications/Tailscale.app/Contents/MacOS/Tailscale"
        if os.path.exists(mac_ts):
            ts = mac_ts
    if ts:
        try:
            out = subprocess.check_output([ts, "status", "--json"], timeout=3, stderr=subprocess.DEVNULL)
            st = json.loads(out.decode("utf-8", "replace"))
            dns = ((st.get("Self") or {}).get("DNSName") or "").strip().rstrip(".")
            if dns and not dns.endswith(".example.ts.net"):
                needles.append(dns.lower())
            uid = (st.get("Self") or {}).get("UserID")
            user = (st.get("User") or {}).get(str(uid)) if uid is not None else None
            login = ((user or {}).get("LoginName") or "").strip()
            if login and not login.endswith("@example.com"):
                needles.append(login.lower())
        except Exception:
            pass
    _REAL_TAILNET_NEEDLES = needles
    return needles


SETTLE_JS = """
(() => {
  // What the page is still doing, for settle(): fetches in flight, and when
  // the DOM, a fetch or the event stream last changed anything.
  if (window.__shot) return;
  const st = (window.__shot = { inflight: 0, last: performance.now(), streams: 0, open: 0, asked: 0, told: 0 });
  const bump = () => { st.last = performance.now(); };
  const realFetch = window.fetch;
  window.fetch = function (...args) {
    st.inflight++;
    bump();
    return realFetch.apply(this, args).finally(() => { st.inflight--; bump(); });
  };
  const RealES = window.EventSource;
  if (RealES) {
    window.EventSource = class extends RealES {
      constructor(...args) {
        super(...args);
        st.streams++;
        this.addEventListener("open", () => { st.open++; bump(); });
        this.addEventListener("message", bump);
      }
    };
  }
  // A worker (the Changes view's highlighter) works out of sight: a message
  // to one is work in flight until a message comes back. A worker that
  // answers less often than it's asked keeps the page busy to the cap,
  // which is the fixed wait, as before.
  const RealWorker = window.Worker;
  if (RealWorker) {
    window.Worker = class extends RealWorker {
      constructor(...args) {
        super(...args);
        this.addEventListener("message", () => { st.told++; bump(); });
      }
      postMessage(...args) {
        st.asked++;
        bump();
        return super.postMessage(...args);
      }
    };
  }
  new MutationObserver(bump).observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
  // A script chunk, stylesheet or image the page loads isn't a fetch: count
  // its arrival as a change too.
  try { new PerformanceObserver(bump).observe({ type: "resource" }); } catch {}
})();
"""

# A page is settled when no fetch is in flight, every event stream it opened
# is open, every worker has answered, and nothing (DOM, fetch, event, a
# resource loaded) has changed for this long.
SETTLE_QUIET_MS = int(os.environ.get("SHOT_QUIET", "400"))
SETTLED_FN = """(quiet) => {
  const st = window.__shot;
  return !!st && st.inflight === 0 && st.open >= st.streams && st.told >= st.asked && performance.now() - st.last >= quiet;
}"""


async def settle(page, cap_ms: int, quiet_ms: int = SETTLE_QUIET_MS) -> None:
    """Wait until the page is settled, but never longer than cap_ms (the
    fixed wait this replaces): a page that keeps moving is shot as before."""
    if cap_ms <= 0:
        return
    try:
        await page.wait_for_function(SETTLED_FN, arg=quiet_ms, timeout=cap_ms, polling=50)
    except Exception as exc:  # a timeout: the page kept moving for cap_ms
        if "Timeout" not in type(exc).__name__ and "Timeout" not in str(exc):
            raise


LONG_DOCKET = Path(__file__).resolve().parent / "screens" / "long-docket.json"


def long_docket(page: dict, now_ms: int) -> dict:
    """A docket's page with the long record of screens/long-docket.json in
    place of its own: ten days and a dozen agents would take the made-up world
    as long to play, and would show in every other shot."""
    plan = json.loads(LONG_DOCKET.read_text(encoding="utf-8"))
    now = dt.datetime.fromtimestamp(now_ms / 1000).astimezone()
    iso = lambda t: t.astimezone(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    ref = lambda a: {"app": a["app"], "host": "local", "block": f"block:{a['role']}", "rex_session": "storefront", "pane": a["role"], "cwd": "~/code/storefront", "role": a["role"]}
    by_role = {a["role"]: a for a in plan["agents"]}

    agents = []
    for a in plan["agents"]:
        last = now - dt.timedelta(days=a.get("left", 0), minutes=5)
        one = {**ref(a), "node": "local", "runtime": "rex", "joined_at": iso(last - dt.timedelta(days=1)), "active_at": iso(last), "on": bool(a.get("on"))}
        if a.get("on"):
            one["live"] = {"block": one["block"], "runtime": "rex", "app": a["app"], "state": a["state"], "kind": None, "msg": None, "since": iso(last), "record": "", "rex_session": "storefront", "pane": a["role"]}
        else:
            one |= {"left_at": iso(last), "left": "ended"}
        agents.append(one)

    rows = []  # (when, who, kind, words, whom a prompt was for)
    for minutes, who, kind, words, *to in plan["today"]:
        rows.append((now - dt.timedelta(minutes=minutes), who, kind, words, to[0] if to else None))
    for back, count in plan["days"]:
        # Whoever hadn't left by then, through a working day.
        here = [a["role"] for a in plan["agents"] if a.get("left", 0) <= back] or ["planner"]
        nine = (now - dt.timedelta(days=back)).replace(hour=9, minute=5, second=0, microsecond=0)
        for i in range(count):
            kind, words = plan["lines"][(i + back) % len(plan["lines"])]
            agent = here[(i * 5 + back) % len(here)]
            who, to = ("you", agent) if kind == "prompt" else (agent, None)
            rows.append((nine + dt.timedelta(minutes=i * 540 // count), who, kind, words, to))
    rows.sort(key=lambda r: r[0])

    entries = []
    for seq, (at, who, kind, words, to) in enumerate(rows, 1):
        a = by_role.get(who)
        actor = {"type": "agent", "id": f"{a['app']}@local", "block": f"block:{who}"} if a else {"type": "person", "id": "you"}
        data: dict = {"block": f"block:{to or who}"}
        if kind == "turn":
            actor = {"type": "hub", "id": "hub@local"}
        elif kind == "prompt":
            data |= {"via": "prompt", "from": None}
        elif kind == "artifact":
            data |= {"name": "notes.md", "source": "agent", "digest": "sha256:0", "size": 900, "media_type": "text/markdown"}
        entries.append({"seq": seq, "id": f"sha256:{seq:064x}", "at": iso(at), "actor": actor, "mark": "witnessed" if kind == "turn" else "said", "kind": "note" if kind == "prompt" else kind, "body": words, "data": data})

    docket = {k: v for k, v in page["docket"].items() if k not in ("agent", "live", "session", "lead", "checks")}
    docket |= {"title": plan["title"], "title_source": "person", "protocol": "none", "agents": agents, "entries": len(entries), "updated_at": entries[-1]["at"]}
    return {**page, "docket": docket, "entries": entries, "head": len(entries), "calls": [], "decisions": [], "queued": [], "verify": {**page["verify"], "entries": len(entries)}}


async def take_one(browser, item: dict, now_ms: int | None) -> None:
    url = item["url"]
    out = Path(item["out"])
    scheme = item.get("scheme", "light")
    size = item.get("size", "desktop")
    script = item.get("script")
    is_file = url.startswith("file://")
    w, h, scale, mobile = parse_size(size)
    init_wait = int(item.get("init_wait", 250 if is_file else int(os.environ.get("SHOT_INIT_WAIT", "1800"))))
    shot_wait = int(item.get("shot_wait", 200 if is_file else int(os.environ.get("SHOT_WAIT", "1200"))))
    # SHOT_FIXED=1 waits the whole of each wait, as before settle() existed.
    fixed = os.environ.get("SHOT_FIXED", "") not in ("", "0") or is_file or item.get("fixed_wait")

    out.parent.mkdir(parents=True, exist_ok=True)
    ctx = await browser.new_context(
        viewport={"width": w, "height": h},
        device_scale_factor=scale,
        color_scheme=scheme,
        is_mobile=mobile,
        has_touch=mobile,
        reduced_motion="reduce",
        # The app's service worker would read past the stand-in below.
        service_workers="block" if item.get("long") else "allow",
    )
    try:
        page = await ctx.new_page()
        if now_ms is not None:
            await page.add_init_script(freeze_clock_js(now_ms))
        await page.add_init_script(inject_css_js())
        if not fixed:
            await page.add_init_script(SETTLE_JS)
        if item.get("long"):

            async def longer(route) -> None:
                # Whole each time, also when asked only for what's new (?after=): the app takes either.
                res = await route.fetch(url=route.request.url.partition("?")[0])
                await route.fulfill(response=res, json=long_docket(await res.json(), now_ms or int(dt.datetime.now().timestamp() * 1000)))

            await page.route(re.compile(rf"/api/dockets/{re.escape(item['long'])}(\?|$)"), longer)
        await page.goto(url, wait_until="load", timeout=30_000)
        try:
            await page.add_style_tag(content=DETERMINISTIC_CSS)
        except Exception as exc:
            msg = str(exc)
            if not item.get("require_css") and ("Content Security Policy" in msg or "style-src" in msg):
                print(f"note: skipped deterministic CSS on {url} (blocked by page CSP)", file=sys.stderr)
            else:
                raise
        if fixed:
            if init_wait > 0:
                await page.wait_for_timeout(init_wait)
        else:
            await settle(page, init_wait)
        if script:
            await page.evaluate("(code) => Promise.resolve((0, eval)(code))", script)
        if fixed:
            if shot_wait > 0:
                await page.wait_for_timeout(shot_wait)
        else:
            await settle(page, shot_wait)
        # Wait for fonts, eager images, and two steady paint frames.
        await page.evaluate(
            """async () => {
              if (document.fonts && document.fonts.ready) await document.fonts.ready;
              const imgs = [...document.images].filter((img) => img.loading !== 'lazy' || img.complete);
              await Promise.race([
                Promise.all(imgs.map((img) => {
                  if (img.complete) return img.decode ? img.decode().catch(() => {}) : Promise.resolve();
                  return new Promise((res) => { img.onload = img.onerror = res; });
                })),
                new Promise((res) => setTimeout(res, 4000)),
              ]);
              await new Promise((r) => requestAnimationFrame(() => requestAnimationFrame(r)));
            }"""
        )
        # Privacy check: never write a screenshot that leaks the host's real
        # tailscale identity or machine/user paths.
        if not is_file:
            raw_body = await page.evaluate("() => document.body ? document.body.innerText : ''") or ""
            body_lower = raw_body.lower()
            for needle in real_tailnet_needles():
                if needle in body_lower:
                    raise RuntimeError(f"privacy leak: {url} rendered real tailscale identity; refusing to write {out}")
            for bad_path in ("/private/var/", "/var/folders/", "/Users/"):
                if bad_path in raw_body:
                    raise RuntimeError(f"privacy leak: {url} rendered host path {bad_path!r}; refusing to write {out}")
        await page.screenshot(path=str(out), animations="disabled")
        print(f"wrote {out}", flush=True)
    finally:
        await ctx.close()


def world_ids(base: str) -> dict:
    """The dockets, memory and image the world's shots open, found by what
    they are (their numbers move as dockets open)."""
    base = base.rstrip("/")
    state = api_get(base, "/api/state")
    dockets = state.get("dockets", [])

    def find_docket(pred, fallback: str) -> str:
        for d in dockets:
            if pred(d):
                return d["id"]
        return fallback

    w_id = find_docket(lambda d: (d.get("agent") or {}).get("pane") == "webhooks", "D-6")
    l_id = find_docket(
        lambda d: (d.get("agent") or {}).get("pane") == "herdr:t1"
        or "landing" in (d.get("title") or "").lower(),
        "D-8",
    )

    mems = api_get(base, "/api/memory?repo=acme/api")
    if isinstance(mems, dict):
        mems = mems.get("memories", [])
    retries_id = next((m["id"] for m in mems if m.get("subject") == "webhook-retries"), "")
    short = retries_id.removeprefix("sha256:")[:12]

    imgs = api_get(base, f"/api/dockets/{l_id}/images").get("images", [])
    hero = next((i.get("original") or i.get("digest") for i in imgs if i.get("image") == "reference"), "")
    return {"w": w_id, "l": l_id, "short": short, "hero": hero}


# Stand-ins for world_ids, to list the shots' names without a world.
NAMES_ONLY = {"w": "D-6", "l": "D-8", "short": "0", "hero": "0"}


def world_manifest(base: str, out_dir: Path, only: str | None = None, ids: dict | None = None) -> list[dict]:
    """Build the full list of views screenshots.sh takes, plus Settings on phone."""
    base = base.rstrip("/")
    ids = ids or world_ids(base)
    w_id, l_id, short, hero = ids["w"], ids["l"], ids["short"], ids["hero"]

    switch_docket = """const seg = [...document.querySelectorAll('.docket-seg button')].find(b => b.textContent.trim() === 'Docket');
  if (seg && !seg.classList.contains('on')) { seg.click(); await new Promise(r => setTimeout(r, 450)); }"""
    switch_tab = lambda label: f"""const tabBtn = [...document.querySelectorAll('.docket-tabs [role="tab"]')].find(b => b.textContent.trim().startsWith({label!r}));
  if (tabBtn) {{ tabBtn.click(); await new Promise(r => setTimeout(r, 400)); }}"""

    intent_js = f"""(async () => {{
  {switch_docket}
  document.querySelector(".docket-main")?.scrollTo(0, 0);
  await new Promise(r => setTimeout(r, 250));
}})()"""
    # Wait for the record's rows, not a fixed time: a busy run once caught its spinner.
    record_js = f"""(async () => {{
  {switch_docket}
  document.querySelector(".verify-chip")?.click();
  for (let i = 0; i < 150 && !document.querySelector(".rec-row"); i++) await new Promise(r => setTimeout(r, 100));
  if (!document.querySelector(".rec-row")) throw new Error("the record didn't load in 15 s");
  await new Promise(r => setTimeout(r, 400));
}})()"""
    runtimes_js = 'document.getElementById("set-runtimes")?.scrollIntoView(); new Promise(r => setTimeout(r, 400))'
    map_js = "[...document.querySelectorAll('[aria-label=View] button')].find(b => b.textContent === 'Map')?.click(); new Promise(r => setTimeout(r, 2500))"
    ask_js = """(async () => {
  const i = document.querySelector('.mem-ask input');
  Object.getOwnPropertyDescriptor(HTMLInputElement.prototype, 'value').set.call(i, 'Why did the migration fail on the replica?');
  i.dispatchEvent(new Event('input', { bubbles: true }));
  await new Promise(r => setTimeout(r, 200));
  [...document.querySelectorAll('.mem-ask button')].find(b => b.textContent === 'Preview')?.click();
  await new Promise(r => setTimeout(r, 1500));
})()"""
    artifact_js = f"""{switch_tab('Artifacts')}
  [...document.querySelectorAll(".art-card")].find(c => c.textContent.includes("Retry design"))?.click();
  await new Promise(r => setTimeout(r, 900));"""
    markup_js = f"""(async () => {{
  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  {switch_docket}
  const file = new File([await (await fetch('/api/blobs/{hero}?name=hero.png')).blob()], 'hero.png', {{ type: 'image/png' }});
  const ta = document.querySelector('.composer textarea');
  ta.scrollIntoView({{ block: 'center' }});
  ta.focus();
  const dt = new DataTransfer();
  dt.items.add(file);
  ta.dispatchEvent(new ClipboardEvent('paste', {{ clipboardData: dt, bubbles: true, cancelable: true }}));
  await sleep(1500);
  document.querySelector('.img-thumb').click();
  await sleep(1200);
  const c = document.querySelector('.markup-canvas');
  const r = c.getBoundingClientRect();
  const at = (x, y) => ({{ clientX: r.left + r.width * x, clientY: r.top + r.height * y }});
  const ev = (type, p) => c.dispatchEvent(new PointerEvent(type, {{ ...p, bubbles: true, pointerId: 1, isPrimary: true, button: 0 }}));
  const drag = async (a, b) => {{
    ev('pointerdown', a);
    await sleep(40);
    for (let i = 1; i <= 6; i++) {{ ev('pointermove', {{ clientX: a.clientX + (b.clientX - a.clientX) * i / 6, clientY: a.clientY + (b.clientY - a.clientY) * i / 6 }}); await sleep(40); }}
    ev('pointerup', b);
    await sleep(80);
  }};
  const tool = async (k) => {{ window.dispatchEvent(new KeyboardEvent('keydown', {{ key: k }})); await sleep(60); }};
  const click = async (p) => {{ ev('pointerdown', p); ev('pointerup', p); await sleep(60); }};
  await tool('b'); await drag(at(0.385, 0.305), at(0.615, 0.375));
  await tool('n'); await click(at(0.64, 0.34)); await click(at(0.625, 0.735));
  await tool('a'); await drag(at(0.84, 0.9), at(0.655, 0.765));
  const set = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set;
  const notes = ['Yearly and monthly as a toggle, yearly first', 'One filled button, on Team only; the others outlined'];
  document.querySelectorAll('.markup-pin textarea').forEach((t, i) => {{ set.call(t, notes[i]); t.dispatchEvent(new Event('input', {{ bubbles: true }})); }});
}})()"""
    images_js = f"""(async () => {{
  {switch_docket}
  document.querySelector(".activity")?.lastElementChild?.scrollIntoView({{ block: "end" }});
  await new Promise(r => setTimeout(r, 400));
}})()"""
    compare_js = f"""(async () => {{
  {switch_docket}
  {switch_tab('Artifacts')}
  [...document.querySelectorAll(".art-card")].find(c => c.textContent.includes("The hero as built"))?.click();
  await new Promise(r => setTimeout(r, 1500));
}})()"""
    # The newest first, so the images just shared are in sight.
    phone_images_js = f"""(async () => {{
  {switch_docket}
  for (let i = 0; i < 50 && document.querySelectorAll('.fd-pic').length < 2; i++) await new Promise(r => setTimeout(r, 100));
  if (document.querySelectorAll('.fd-pic').length < 2) throw new Error("the shared images aren't in the activity");
}})()"""
    # A long record on a phone: part way down yesterday, and its two lists.
    drawn = """for (let i = 0; i < 100 && !document.querySelector('.fd-item'); i++) await new Promise(r => setTimeout(r, 100));"""
    phone_activity_js = f"""(async () => {{
  {drawn}
  const body = document.querySelector('.docket-body');
  body.scrollTop = 900;
  await new Promise(r => setTimeout(r, 300));
  // Up a little: the sections and filters come back.
  body.scrollTop -= 60;
  await new Promise(r => setTimeout(r, 1800));
}})()"""
    phone_open_js = lambda sel: f"""(async () => {{
  {drawn}
  document.querySelector({sel!r}).click();
  await new Promise(r => setTimeout(r, 500));
}})()"""
    phone_artifact_js = f"""(async () => {{
  {switch_docket}
  {artifact_js}
}})()"""
    call_js = f"""(async () => {{
  {switch_docket}
  {switch_tab('Calls')}
  document.querySelector(".calls")?.scrollIntoView({{ block: "start" }});
  await new Promise(r => setTimeout(r, 300));
}})()"""
    inbox_undo_js = """(async () => {
  const deny = [...document.querySelectorAll('.inbox-item button')].find(b => b.textContent.trim() === 'Deny');
  if (deny) { deny.click(); await new Promise(r => setTimeout(r, 350)); }
})()"""
    display_menu_js = """(async () => {
  const btn = [...document.querySelectorAll('button')].find(b => b.textContent.trim() === 'Display');
  if (btn) { btn.click(); await new Promise(r => setTimeout(r, 350)); }
})()"""
    settings_lua_js = """(async () => {
  const btn = [...document.querySelectorAll('#set-lua button, button')].find(b => b.textContent.includes('Preview move') || b.textContent.includes('Preview migration'));
  if (btn) { btn.click(); await new Promise(r => setTimeout(r, 700)); }
})()"""
    phone_customize_js = """(async () => {
  const more = [...document.querySelectorAll('.tabbar button')].find(b => b.textContent.includes('More'));
  if (more) { more.click(); await new Promise(r => setTimeout(r, 350)); }
  const custom = [...document.querySelectorAll('button')].find(b => b.textContent.includes('Customize phone'));
  if (custom) { custom.click(); await new Promise(r => setTimeout(r, 350)); }
})()"""
    phone_filter_js = """(async () => {
  const btn = [...document.querySelectorAll('.inbox-toolbar-phone button')].find(b => b.textContent.includes('Filter'));
  if (btn) { btn.click(); await new Promise(r => setTimeout(r, 350)); }
})()"""
    mem = f"#/memory/acme/api/@{short}" if short else "#/memory/acme/api"

    items: list[dict] = []
    for look in ("light", "dark"):
        if hero:
            items.append({"url": f"{base}/#/d/{l_id}", "out": str(out_dir / f"images-markup-{look}.png"), "scheme": look, "size": "desktop", "script": markup_js})
            items.append({"url": f"{base}/#/d/{l_id}", "out": str(out_dir / f"images-{look}.png"), "scheme": look, "size": "desktop", "script": images_js})
            items.append({"url": f"{base}/#/d/{l_id}", "out": str(out_dir / f"images-compare-{look}.png"), "scheme": look, "size": "desktop", "script": compare_js})
            items.append({"url": f"{base}/#/d/{l_id}", "out": str(out_dir / f"phone-images-{look}.png"), "scheme": look, "size": "phone", "script": phone_images_js})

    if only == "images":
        for it in items:
            it["require_css"] = True
        return items

    for look in ("light", "dark"):
        items.extend([
            {"url": f"{base}/#/d/{w_id}", "out": str(out_dir / f"docket-{look}.png"), "scheme": look, "size": "desktop", "script": intent_js},
            {"url": f"{base}/#/inbox", "out": str(out_dir / f"inbox-{look}.png"), "scheme": look, "size": "desktop"},
            {"url": f"{base}/#/inbox", "out": str(out_dir / f"inbox-undo-{look}.png"), "scheme": look, "size": "desktop", "script": inbox_undo_js},
            {"url": f"{base}/#/view/active", "out": str(out_dir / f"display-menu-{look}.png"), "scheme": look, "size": "desktop", "script": display_menu_js},
            {"url": f"{base}/#/saved/by-repo", "out": str(out_dir / f"saved-views-{look}.png"), "scheme": look, "size": "desktop"},
            {"url": f"{base}/#/reviews", "out": str(out_dir / f"reviews-{look}.png"), "scheme": look, "size": "desktop"},
            {"url": f"{base}/#/d/{w_id}", "out": str(out_dir / f"record-{look}.png"), "scheme": look, "size": "desktop", "script": record_js},
            {"url": f"{base}/#/recap", "out": str(out_dir / f"recap-{look}.png"), "scheme": look, "size": "desktop"},
            {"url": f"{base}/{mem}", "out": str(out_dir / f"memory-{look}.png"), "scheme": look, "size": "desktop"},
            {"url": f"{base}/{mem}", "out": str(out_dir / f"memory-map-{look}.png"), "scheme": look, "size": "desktop", "script": map_js},
            {"url": f"{base}/#/memory/acme/api", "out": str(out_dir / f"memory-ask-{look}.png"), "scheme": look, "size": "desktop", "script": ask_js},
            {"url": f"{base}/#/memory/acme/api", "out": str(out_dir / f"phone-memory-{look}.png"), "scheme": look, "size": "phone"},
            {"url": f"{base}/#/d/{w_id}/changes", "out": str(out_dir / f"changes-{look}.png"), "scheme": look, "size": "desktop"},
            {"url": f"{base}/#/d/{w_id}", "out": str(out_dir / f"call-{look}.png"), "scheme": look, "size": "desktop", "script": call_js},
            {"url": f"{base}/#/settings", "out": str(out_dir / f"settings-{look}.png"), "scheme": look, "size": "desktop"},
            {"url": f"{base}/#/settings/setup", "out": str(out_dir / f"settings-setup-{look}.png"), "scheme": look, "size": "desktop"},
            {"url": f"{base}/#/settings/repos", "out": str(out_dir / f"settings-repos-{look}.png"), "scheme": look, "size": "desktop"},
            {"url": f"{base}/#/settings/lua", "out": str(out_dir / f"settings-lua-{look}.png"), "scheme": look, "size": "desktop", "script": settings_lua_js},
            {"url": f"{base}/#/settings/notifications", "out": str(out_dir / f"settings-locked-{look}.png"), "scheme": look, "size": "desktop"},
            {"url": f"{base}/#/settings", "out": str(out_dir / f"phone-settings-{look}.png"), "scheme": look, "size": "phone"},
            {"url": f"{base}/#/settings/runtimes", "out": str(out_dir / f"runtimes-{look}.png"), "scheme": look, "size": "desktop", "script": runtimes_js},
            {"url": f"{base}/#/agents", "out": str(out_dir / f"agents-{look}.png"), "scheme": look, "size": "desktop"},
            {"url": f"{base}/#/traffic", "out": str(out_dir / f"traffic-{look}.png"), "scheme": look, "size": "desktop", "shot_wait": 5000},
            {"url": f"{base}/#/traffic", "out": str(out_dir / f"phone-traffic-{look}.png"), "scheme": look, "size": "phone", "shot_wait": 5000},
            {"url": f"{base}/#/d/{l_id}", "out": str(out_dir / f"docket-herdr-{look}.png"), "scheme": look, "size": "desktop", "script": intent_js},
            {"url": f"{base}/#/d/{w_id}", "out": str(out_dir / f"phone-chat-{look}.png"), "scheme": look, "size": "phone"},
            {"url": f"{base}/#/inbox", "out": str(out_dir / f"phone-inbox-{look}.png"), "scheme": look, "size": "phone"},
            {"url": f"{base}/#/inbox", "out": str(out_dir / f"phone-inbox-filter-{look}.png"), "scheme": look, "size": "phone", "script": phone_filter_js},
            {"url": f"{base}/#/inbox", "out": str(out_dir / f"phone-customize-{look}.png"), "scheme": look, "size": "phone", "script": phone_customize_js},
            {"url": f"{base}/#/view/active", "out": str(out_dir / f"phone-active-{look}.png"), "scheme": look, "size": "phone"},
            {"url": f"{base}/#/d/{w_id}", "out": str(out_dir / f"phone-artifact-{look}.png"), "scheme": look, "size": "phone", "script": phone_artifact_js},
            {"url": f"{base}/#/d/{w_id}", "out": str(out_dir / f"phone-activity-{look}.png"), "scheme": look, "size": "phone", "script": phone_activity_js, "long": w_id},
            {"url": f"{base}/#/d/{w_id}", "out": str(out_dir / f"phone-days-{look}.png"), "scheme": look, "size": "phone", "script": phone_open_js(".fd-day-name"), "long": w_id},
            {"url": f"{base}/#/d/{w_id}", "out": str(out_dir / f"phone-agents-{look}.png"), "scheme": look, "size": "phone", "script": phone_open_js(".fd-pill-agent"), "long": w_id},
        ])
    for it in items:
        it["require_css"] = True
    return items


def shot_jobs() -> int:
    """How many shots render at once: SHOT_JOBS, else 6 (WebKit gives each
    page its own process; past that the hub and the disk are what wait)."""
    raw = os.environ.get("SHOT_JOBS", "6")
    try:
        n = int(raw)
    except ValueError:
        raise SystemExit(f"SHOT_JOBS wants a whole number, not {raw!r}")
    if n < 1:
        raise SystemExit(f"SHOT_JOBS wants a number above 0, not {n}")
    return n


def pick(items: list[dict], patterns: str | None) -> list[dict]:
    """The items whose file name (without .png) matches one of the
    comma-separated globs, such as "traffic-*,phone-traffic-dark"."""
    if not patterns:
        return items
    import fnmatch

    globs = [g.strip() for g in patterns.split(",") if g.strip()]
    picked = [it for it in items if any(fnmatch.fnmatchcase(Path(it["out"]).stem, g) for g in globs)]
    if not picked:
        names = ", ".join(sorted(Path(it["out"]).stem for it in items))
        raise SystemExit(f"no shot matches {patterns!r}; the shots are: {names}")
    return picked


def run_batch(items: list[dict], now_ms: int | None) -> None:
    import asyncio

    from playwright.async_api import async_playwright

    async def main() -> None:
        jobs = min(shot_jobs(), max(1, len(items)))
        async with async_playwright() as p:
            browser = await p.webkit.launch()
            try:
                gate = asyncio.Semaphore(jobs)
                failures: list[str] = []

                async def one(item: dict) -> None:
                    async with gate:
                        try:
                            await take_one(browser, item, now_ms)
                        except Exception as exc:
                            failures.append(f"{Path(item['out']).name}: {exc}")
                            print(f"FAILED {item['out']}: {exc}", file=sys.stderr, flush=True)

                # Started in order, so a shot that changes the world (a Deny
                # undone, an image pasted) starts before the ones after it, as
                # it did one at a time.
                await asyncio.gather(*(one(it) for it in items))
                if failures:
                    raise SystemExit(f"{len(failures)} shot(s) failed:\n  " + "\n  ".join(failures))
            finally:
                await browser.close()

    asyncio.run(main())


def run_diff(dir_a: Path, dir_b: Path) -> int:
    from PIL import Image, ImageChops

    if not dir_a.is_dir() or not dir_b.is_dir():
        print(f"diff requires two directories: {dir_a} {dir_b}", file=sys.stderr)
        return 2

    files_a = {p.name: p for p in sorted(dir_a.glob("*.png"))}
    files_b = {p.name: p for p in sorted(dir_b.glob("*.png"))}
    all_names = sorted(set(files_a) | set(files_b))
    if not all_names:
        print("no PNG files found to diff", file=sys.stderr)
        return 2

    failures = 0
    total_changed = 0
    for name in all_names:
        if name not in files_b:
            print(f"{name}: MISSING in {dir_b}")
            failures += 1
            continue
        if name not in files_a:
            print(f"{name}: EXTRA in {dir_b}")
            failures += 1
            continue
        with Image.open(files_a[name]) as ia_raw, Image.open(files_b[name]) as ib_raw:
            ia = ia_raw.convert("RGBA")
            ib = ib_raw.convert("RGBA")
            if ia.size != ib.size:
                print(f"{name}: SIZE MISMATCH {ia.size[0]}x{ia.size[1]} vs {ib.size[0]}x{ib.size[1]}")
                failures += 1
                continue
            diff = ImageChops.difference(ia, ib)
            r, g, b, a = diff.split()
            mask = ImageChops.lighter(ImageChops.lighter(r, g), ImageChops.lighter(b, a))
            changed = sum(mask.histogram()[1:])
            total_changed += changed
            print(f"{name}: {changed} changed pixels")
            if changed > 0:
                failures += 1

    print(f"total: {total_changed} changed pixels across {len(all_names)} images ({failures} failures)")
    return 0 if failures == 0 else 1


def parse_now(args: list[str]) -> tuple[int | None, list[str]]:
    now_ms = int(os.environ["WH_SHOT_NOW_MS"]) if os.environ.get("WH_SHOT_NOW_MS") else None
    rest: list[str] = []
    i = 0
    while i < len(args):
        if args[i] == "--now" and i + 1 < len(args):
            now_ms = int(args[i + 1])
            i += 2
        else:
            rest.append(args[i])
            i += 1
    return now_ms, rest


SETTINGS_SECTIONS = [
    ("orders", "Standing orders"),
    ("gates", "Gates"),
    ("runtimes", "Runtimes"),
    ("agents", "Agents"),
    ("repos", "Repos"),
    ("build", "Build"),
    ("review", "Review"),
    ("guides", "Guides & briefs"),
    ("memory", "Memory"),
    ("notifications", "Notifications"),
    ("costs", "Costs"),
    ("setup", "Setup"),
    ("lua", "Lua & files"),
    ("hub", "Hub"),
]


def run_check_settings_links(base: str) -> int:
    from playwright.sync_api import sync_playwright

    base = base.rstrip("/")
    failures = 0
    with sync_playwright() as p:
        browser = p.webkit.launch()
        for size in ("desktop", "phone"):
            w, h, scale, is_mobile = parse_size(size)
            ctx = browser.new_context(
                viewport={"width": w, "height": h},
                device_scale_factor=scale,
                color_scheme="light",
                is_mobile=is_mobile,
                has_touch=is_mobile,
            )
            page = ctx.new_page()
            for sec_id, label in SETTINGS_SECTIONS:
                page.goto(f"{base}/#/settings/{sec_id}", wait_until="networkidle")
                page.wait_for_selector(f"#set-{sec_id} h2", timeout=10000)
                page.wait_for_timeout(450)
                info = page.evaluate(
                    """(secId) => {
                      const h2 = document.querySelector(`#set-${secId} h2`);
                      const r = h2 ? h2.getBoundingClientRect() : null;
                      const on = document.querySelector('.set-toc-item.on');
                      return {
                        top: r ? Math.round(r.top) : null,
                        active: on ? on.textContent.trim() : null,
                      };
                    }""",
                    sec_id,
                )
                top = info["top"]
                active = info["active"]
                ok_top = top is not None and 0 <= top <= 200
                ok_nav = True if size == "phone" else (active == label)
                status = "ok" if (ok_top and ok_nav) else "FAIL"
                print(f"{status:4s} {size:7s} /#/settings/{sec_id:<14s} h2.top={top}px nav={active!r}")
                if not (ok_top and ok_nav):
                    failures += 1
            ctx.close()
        browser.close()
    print(f"settings deep-link check: {len(SETTINGS_SECTIONS) * 2 - failures}/{len(SETTINGS_SECTIONS) * 2} passed ({failures} failures)")
    return 0 if failures == 0 else 1


def main(argv: list[str]) -> int:
    if len(argv) >= 3 and argv[0] == "--diff":
        return run_diff(Path(argv[1]), Path(argv[2]))

    if len(argv) >= 2 and argv[0] == "--check-settings-links":
        return run_check_settings_links(argv[1])

    now_ms, args = parse_now(argv)

    if args[:1] == ["--names"]:
        # The world's shots by name (docs/images, without .png), one a line.
        for it in world_manifest("http://names.invalid", Path("."), ids=NAMES_ONLY):
            print(Path(it["out"]).stem)
        return 0

    if len(args) >= 2 and args[0] == "--batch":
        manifest = json.loads(Path(args[1]).read_text(encoding="utf-8"))
        run_batch(manifest, now_ms)
        return 0

    if len(args) >= 3 and args[0] == "--world":
        base = args[1]
        out_dir = Path(args[2])
        only = None
        patterns = None
        rest = args[3:]
        while rest:
            if rest[0] == "--only" and len(rest) >= 2:
                only, rest = rest[1], rest[2:]
            elif rest[0] == "--pick" and len(rest) >= 2:
                patterns, rest = rest[1], rest[2:]
            else:
                print(f"unknown --world argument: {rest[0]}", file=sys.stderr)
                return 2
        if now_ms is None:
            now_ms = anchor_now_ms(base)
        items = pick(world_manifest(base, out_dir, only=only), patterns)
        run_batch(items, now_ms)
        return 0

    if len(args) < 2:
        print(
            "usage:\n"
            "  shot.py URL OUT.png [light|dark] [desktop|phone|hero|social] [SCRIPT] [--now MS]\n"
            "  shot.py --batch MANIFEST.json [--now MS]\n"
            "  shot.py --world BASE_URL OUT_DIR [--now MS] [--only images] [--pick GLOB,...]\n"
            "  shot.py --diff DIR_A DIR_B",
            file=sys.stderr,
        )
        return 2

    url = args[0]
    out = args[1]
    scheme = args[2] if len(args) > 2 else "light"
    size = args[3] if len(args) > 3 else "desktop"
    script = args[4] if len(args) > 4 else None
    run_batch([{"url": url, "out": out, "scheme": scheme, "size": size, "script": script}], now_ms)
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
