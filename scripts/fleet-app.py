#!/usr/bin/env python3
"""The phone's one app, driven in headless Chrome for the fleet's end to end
(scripts/fleet-e2e-p8.sh): the app at one stand-in hub's address, reading the
other's at its own. Headless only, with a mock keychain, so nothing asks the
person at the Mac for anything.

    uv run -q --with playwright python -I scripts/fleet-app.py answer APP DOCKET TEXT
        the Inbox at APP shows DOCKET's ask TEXT; Approve it
    uv run -q --with playwright python -I scripts/fleet-app.py shows APP DOCKET [DOCKET...] --not DOCKET... --away WORDS
        the docket list at APP shows each DOCKET, none after --not, and says WORDS
    uv run -q --with playwright python -I scripts/fleet-app.py refused PAGE HUB DOCKET
        a page at PAGE (another address) can't read HUB, nor write to it

Exits non-zero, saying what it saw, when the app doesn't.
"""
import json
import sys

from playwright.sync_api import sync_playwright

TIMEOUT = 30_000


def browser(p):
    args = ["--use-mock-keychain", "--password-store=basic", "--no-first-run"]
    try:
        return p.chromium.launch(headless=True, args=args)
    except Exception as e:
        if "Executable doesn't exist" not in str(e):
            raise
    # Playwright's own Chromium isn't downloaded: the installed Chrome, as headless, in a scratch profile.
    return p.chromium.launch(channel="chrome", headless=True, args=args)


def answer(page, app: str, docket: str, text: str) -> None:
    page.goto(f"{app}/#/inbox")
    row = page.locator(".inbox-item").filter(has_text=text).first
    try:
        row.wait_for(timeout=TIMEOUT)
    except Exception:
        sys.exit(f"the Inbox at {app} doesn't show {docket}'s ask {text!r}: {page.inner_text('body')[:2000]}")
    button = row.get_by_role("button", name="Approve", exact=True)
    try:
        button.wait_for(timeout=TIMEOUT)
        with page.expect_response(lambda r: r.url.endswith(f"/api/dockets/{docket}/approve"), timeout=TIMEOUT) as got:
            button.click()
    except Exception as e:
        sys.exit(f"no Approve for {docket}'s ask: {e}\n{row.inner_text()}")
    r = got.value
    if r.status != 200:
        sys.exit(f"the approve came back {r.status}: {r.text()}")
    print(json.dumps({"approved": docket, "url": r.url}))


def shows(page, app: str, want: list, not_: list, away: str) -> None:
    page.goto(f"{app}/#/view/active")
    for d in want:
        try:
            page.get_by_text(d, exact=True).first.wait_for(timeout=TIMEOUT)
        except Exception:
            sys.exit(f"the list at {app} doesn't show {d}: {page.inner_text('body')[:2000]}")
    if away:
        try:
            page.locator(".away-mac").filter(has_text=away).first.wait_for(timeout=TIMEOUT)
        except Exception:
            sys.exit(f"the app at {app} doesn't say {away!r}: {page.inner_text('body')[:2000]}")
    body = page.inner_text("body")
    for d in not_:
        if d in body:
            sys.exit(f"the list at {app} shows {d}, which it shouldn't")
    print(json.dumps({"shows": want, "away": page.locator(".away-mac").all_inner_texts()}))


def refused(page, at: str, hub: str, docket: str) -> None:
    page.goto(at)
    got = page.evaluate(
        """async ([hub, docket]) => {
          const out = {};
          try { await (await fetch(`${hub}/api/state`)).json(); out.read = "read"; } catch (e) { out.read = "refused"; }
          try {
            const r = await fetch(`${hub}/api/dockets/${docket}/note`, { method: "POST", headers: { "Content-Type": "application/json", "X-Wheelhouse": "web" }, body: JSON.stringify({ body: "from another address" }) });
            out.write = `answered ${r.status}`;
          } catch (e) { out.write = "refused"; }
          return out;
        }""",
        [hub, docket],
    )
    if got != {"read": "refused", "write": "refused"}:
        sys.exit(f"a page at {at} reached {hub}: {got}")
    print(json.dumps(got))


def main() -> None:
    args = sys.argv[1:]
    if not args:
        sys.exit(__doc__)
    with sync_playwright() as p:
        b = browser(p)
        page = b.new_page(viewport={"width": 1280, "height": 900})
        page.set_default_timeout(TIMEOUT)
        try:
            if args[0] == "answer" and len(args) == 4:
                answer(page, *args[1:])
            elif args[0] == "shows" and len(args) >= 3:
                rest, want, not_, away, mode = args[2:], [], [], "", "want"
                for a in rest:
                    if a in ("--not", "--away"):
                        mode = a
                    elif mode == "want":
                        want.append(a)
                    elif mode == "--not":
                        not_.append(a)
                    else:
                        away = a
                shows(page, args[1], want, not_, away)
            elif args[0] == "refused" and len(args) == 4:
                refused(page, *args[1:])
            else:
                sys.exit(__doc__)
        finally:
            b.close()


if __name__ == "__main__":
    main()
