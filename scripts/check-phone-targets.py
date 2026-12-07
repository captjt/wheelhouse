#!/usr/bin/env python3
"""Automated Playwright WebKit 44pt phone touch-target and overflow check.

Runs via:
    uv run --with playwright python -I scripts/check-phone-targets.py BASE_URL

Opens WebKit at 390x844 (device_scale_factor=3, has_touch=True, is_mobile=True),
visits Inbox, Active, Reviews, Builds, Agents, and the first open docket
(checking both Chat and Docket views), and asserts:
  1. Every visible interactive element has width >= 43.5px and height >= 43.5px
     (allowing 0.5px subpixel rounding for 44pt CSS targets).
  2. No unintended horizontal overflow (document.documentElement.scrollWidth <= 391).
"""

from __future__ import annotations

import argparse
import json
import sys
import urllib.request
from typing import Any

VIEWPORT_W = 390
VIEWPORT_H = 844
MIN_TARGET = 43.5
MAX_SCROLL_W = 391

AUDIT_JS = """
(minTarget) => {
  const SELECTOR = 'button, a.btn, [role="tab"], [role="button"], select, input[type="checkbox"], input[type="radio"]';
  const vw = window.innerWidth;
  const vh = window.innerHeight;
  const scrollWidth = document.documentElement.scrollWidth;

  function isHiddenOrClipped(el) {
    for (let n = el; n && n.nodeType === 1; n = n.parentElement) {
      if (n.getAttribute("aria-hidden") === "true" || n.hasAttribute("inert") || n.hidden) return true;
      const cs = getComputedStyle(n);
      if (cs.display === "none" || cs.visibility === "hidden" || parseFloat(cs.opacity) === 0) return true;
      if (n !== el && (cs.overflow === "hidden" || cs.overflowX === "hidden" || cs.overflowY === "hidden" || cs.overflow === "clip")) {
        const nr = n.getBoundingClientRect();
        if (nr.width === 0 || nr.height === 0) return true;
      }
    }
    return false;
  }

  const els = Array.from(document.querySelectorAll(SELECTOR));
  let checked = 0;
  const violations = [];

  for (const el of els) {
    // Disabled checkboxes in Markdown prose are decorative glyphs, not interactive controls.
    if (el.matches('.prose input[type="checkbox"]:disabled')) continue;
    if (isHiddenOrClipped(el)) continue;

    const rect = el.getBoundingClientRect();
    if (rect.width <= 0 || rect.height <= 0) continue;
    // Must intersect the viewport horizontally and vertically.
    if (rect.right <= 0 || rect.left >= vw || rect.bottom <= 0 || rect.top >= vh) continue;

    checked += 1;
    if (rect.width < minTarget || rect.height < minTarget) {
      const tag = el.tagName.toLowerCase();
      const cls = typeof el.className === "string" ? el.className.trim().replace(/\\s+/g, ".") : "";
      const txt = (el.getAttribute("aria-label") || el.innerText || el.textContent || "")
        .trim()
        .replace(/\\s+/g, " ")
        .slice(0, 60);
      violations.push({
        tag,
        cls,
        text: txt,
        width: Math.round(rect.width * 10) / 10,
        height: Math.round(rect.height * 10) / 10,
      });
    }
  }

  return { checked, violations, scrollWidth, vw };
}
"""


def fetch_state(base_url: str, timeout: float = 15.0) -> dict[str, Any]:
    req = urllib.request.Request(
        f"{base_url.rstrip('/')}/api/state",
        headers={"x-wheelhouse": "1"},
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return json.loads(resp.read().decode("utf-8"))


def pick_open_docket(state: dict[str, Any]) -> str | None:
    dockets = state.get("dockets") or []
    open_dockets = [d for d in dockets if d.get("status") in ("todo", "in_progress")]
    # Prefer an open agent docket so we exercise both Chat and Docket tabs.
    for d in open_dockets:
        if d.get("protocol") == "agent" and d.get("agent"):
            return str(d["id"])
    if open_dockets:
        return str(open_dockets[0]["id"])
    if dockets:
        return str(dockets[0]["id"])
    return None


def wait_view_ready(page: Any, docket: bool = False) -> None:
    if docket:
        page.wait_for_selector(".phone .view.docket .m-nav", timeout=10_000)
    else:
        page.wait_for_selector(".phone .view", timeout=10_000)
    page.wait_for_timeout(450)


def run_audit(page: Any, label: str) -> list[str]:
    result = page.evaluate(AUDIT_JS, MIN_TARGET)
    checked = int(result["checked"])
    violations = result["violations"]
    scroll_w = int(result["scrollWidth"])

    errors: list[str] = []
    overflow_note = ""
    if scroll_w > MAX_SCROLL_W:
        overflow_note = f", OVERFLOW scrollWidth={scroll_w} > {MAX_SCROLL_W}"
        errors.append(f"[{label}] horizontal overflow: scrollWidth={scroll_w} (max {MAX_SCROLL_W})")

    print(f"{label}: checked {checked} controls, {len(violations)} under 44pt{overflow_note}")

    for v in violations:
        cls = f".{v['cls']}" if v["cls"] else ""
        text = f' "{v["text"]}"' if v["text"] else ""
        msg = f"  - <{v['tag']}{cls}>{text}: {v['width']}x{v['height']}"
        print(msg)
        errors.append(f"[{label}]{msg}")

    return errors


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(description="Verify phone 44pt touch targets on WebKit 390x844.")
    parser.add_argument("base_url", help="Wheelhouse hub base URL, e.g. http://127.0.0.1:8787")
    parser.add_argument("--docket", help="Explicit docket ID to check (defaults to first open docket from /api/state)")
    args = parser.parse_args(argv)

    base_url = args.base_url.rstrip("/")
    docket_id = args.docket
    if not docket_id:
        try:
            state = fetch_state(base_url)
            docket_id = pick_open_docket(state)
        except Exception as exc:
            print(f"ERROR: failed to read {base_url}/api/state: {exc}", file=sys.stderr)
            return 2

    from playwright.sync_api import sync_playwright

    all_errors: list[str] = []
    views = [
        ("inbox", "/#/inbox"),
        ("active", "/#/view/active"),
        ("reviews", "/#/reviews"),
        ("builds", "/#/builds"),
        ("agents", "/#/agents"),
    ]

    with sync_playwright() as p:
        browser = p.webkit.launch(headless=True)
        context = browser.new_context(
            viewport={"width": VIEWPORT_W, "height": VIEWPORT_H},
            device_scale_factor=3,
            has_touch=True,
            is_mobile=True,
            reduced_motion="reduce",
        )
        page = context.new_page()

        try:
            for idx, (label, route) in enumerate(views):
                if idx == 0:
                    page.goto(f"{base_url}{route}", wait_until="domcontentloaded", timeout=15_000)
                else:
                    page.evaluate("(h) => { window.location.hash = h; }", route[1:])
                wait_view_ready(page, docket=False)
                all_errors.extend(run_audit(page, label))

            if docket_id:
                page.evaluate("(h) => { window.location.hash = h; }", f"/d/{docket_id}")
                wait_view_ready(page, docket=True)

                chat_tab = page.locator('.m-nav .docket-seg button[role="tab"]', has_text="Chat")
                docket_tab = page.locator('.m-nav .docket-seg button[role="tab"]', has_text="Docket")

                if chat_tab.count() > 0 and docket_tab.count() > 0:
                    chat_tab.first.click()
                    page.wait_for_selector(".phone .view.docket .chat", timeout=10_000)
                    page.wait_for_timeout(350)
                    all_errors.extend(run_audit(page, f"docket/{docket_id} (Chat)"))

                    docket_tab.first.click()
                    page.wait_for_selector(".phone .view.docket .docket-body", timeout=10_000)
                    page.wait_for_timeout(350)
                    all_errors.extend(run_audit(page, f"docket/{docket_id} (Docket)"))
                else:
                    all_errors.extend(run_audit(page, f"docket/{docket_id} (Docket)"))
            else:
                print("docket: skipped (no dockets in /api/state)")
        finally:
            context.close()
            browser.close()

    if all_errors:
        print(f"\nFAIL: {len(all_errors)} phone target/overflow issue(s) found.", file=sys.stderr)
        return 1

    print("\nPASS: all checked phone controls >= 44pt with no horizontal overflow.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
